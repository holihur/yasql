//! IR compiler, safe JIT-style plan cache, and VM dispatch.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use yasql_core::types::{MysqlError, SqlResult};

use yasql_sql::ast;
use crate::ir::{fold_stmt, stmt_has_foldable, stmt_has_write, validate_stmt_exprs};
use crate::kv::{execute_kv_with_opcode, KvCommand, KvOpcode, KvStore};
use crate::RespValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKind {
    SqlRead,
    SqlWrite,
    SqlFast,
    Kv,
}

#[derive(Debug, Clone)]
pub enum IrOp {
    SqlShape(PlanKind, usize),
    FastSql(u32),
    Kv(KvOpcode, usize),
}

#[derive(Debug, Clone)]
pub struct CompiledPlan {
    pub key: u64,
    pub kind: PlanKind,
    pub ops: Vec<IrOp>,
    pub lowered_exprs: usize,
}

/// Execution backend for SQL plans (implemented by the SQL engine over Storage).
pub trait SqlExecutor {
    type Outcome;
    fn execute_ast(&mut self, stmt: &ast::Stmt) -> SqlResult<Self::Outcome>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeStats {
    pub compiles: u64,
    pub cache_hits: u64,
    pub executions: u64,
    pub evictions: u64,
}

const CACHE_LIMIT: usize = 2048;

struct PlanCache {
    map: HashMap<u64, Arc<CompiledPlan>>,
    order: VecDeque<u64>,
}

pub struct IrRuntime {
    cache: RwLock<PlanCache>,
    compiles: AtomicU64,
    cache_hits: AtomicU64,
    executions: AtomicU64,
    evictions: AtomicU64,
    kv_lock: std::sync::Mutex<()>,
    scripts: std::sync::Mutex<HashMap<String, Vec<u8>>>,
    id: u64,
}

fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for part in parts {
        for &b in *part {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Normalize SQL into a parameter/value-independent shape (literals -> ?,
/// whitespace collapsed) for shape-based plan caching.
pub fn sql_shape(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if c == q {
                if i + 1 < bytes.len() && bytes[i + 1] == q {
                    i += 2;
                    continue;
                }
                quote = None;
                out.push('?');
            } else if c == b'\\' && q == b'\'' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => {
                quote = Some(c);
                out.push('?');
                i += 1;
            }
            b'0'..=b'9' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                    i += 1;
                }
                out.push('?');
            }
            c if c.is_ascii_whitespace() => {
                if !out.ends_with(' ') && !out.is_empty() {
                    out.push(' ');
                }
                i += 1;
            }
            c => {
                out.push(c.to_ascii_lowercase() as char);
                i += 1;
            }
        }
    }
    out.trim().to_string()
}

fn shape_hash(prefix: &[u8], sql: &str) -> u64 {
    // Allocation-free equivalent of hashing `sql_shape(sql)`:
    // literals/numbers -> '?', quotes stripped, whitespace collapsed, lowercase.
    let mut h = fnv1a(&[prefix]);
    let feed = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x100000001b3);
        }
    };
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut pending_space = false;
    let mut wrote_any = false;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if c == q {
                if i + 1 < bytes.len() && bytes[i + 1] == q {
                    i += 2;
                    continue;
                }
                quote = None;
                if pending_space {
                    feed(&mut h, b" ");
                    pending_space = false;
                }
                feed(&mut h, b"?");
                wrote_any = true;
            } else if c == b'\\' && q == b'\'' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => {
                quote = Some(c);
                i += 1;
            }
            b'0'..=b'9' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.') {
                    i += 1;
                }
                if pending_space && wrote_any {
                    feed(&mut h, b" ");
                }
                pending_space = false;
                feed(&mut h, b"?");
                wrote_any = true;
            }
            c if c.is_ascii_whitespace() => {
                if wrote_any {
                    pending_space = true;
                }
                i += 1;
            }
            c => {
                if pending_space && wrote_any {
                    feed(&mut h, b" ");
                }
                pending_space = false;
                feed(&mut h, &[c.to_ascii_lowercase()]);
                wrote_any = true;
                i += 1;
            }
        }
    }
    h
}

fn sql_cache_key(sql: &str) -> u64 {
    shape_hash(b"sql-shape", sql)
}

fn fast_cache_key(sql: &str) -> u64 {
    shape_hash(b"fast-shape", sql)
}

thread_local! {
    static LAST_FAST: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

fn kv_cache_key(cmd: &KvCommand) -> u64 {
    let shape = cmd.shape_key();
    fnv1a(&[b"kv", shape.as_bytes()])
}

impl std::fmt::Debug for IrRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrRuntime")
            .field("id", &self.id)
            .field("stats", &self.stats())
            .field("cached_plans", &self.cache_len())
            .finish()
    }
}

impl Default for IrRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl IrRuntime {
    pub fn new() -> IrRuntime {
        IrRuntime {
            cache: RwLock::new(PlanCache { map: HashMap::new(), order: VecDeque::new() }),
            compiles: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            executions: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            kv_lock: std::sync::Mutex::new(()),
            scripts: std::sync::Mutex::new(HashMap::new()),
            id: NEXT_RUNTIME_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn stats(&self) -> RuntimeStats {
        RuntimeStats {
            compiles: self.compiles.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            executions: self.executions.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    pub fn cache_len(&self) -> usize {
        self.cache.read().unwrap_or_else(|e| e.into_inner()).map.len()
    }

    pub fn clear_cache(&self) {
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        cache.map.clear();
        cache.order.clear();
    }

    /// Per-server KV serialization lock (replaces global static lock).
    pub fn kv_lock_handle(&self) -> &std::sync::Mutex<()> {
        &self.kv_lock
    }

    /// Cache a Lua script and return its lowercase SHA1 digest.
    pub fn script_load(&self, script: &[u8]) -> String {
        let sha = crate::sha1_hex(script);
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sha.clone(), script.to_vec());
        sha
    }

    /// Fetch a cached script by SHA1 digest (case-insensitive hex).
    pub fn script_get(&self, sha: &str) -> Option<Vec<u8>> {
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&sha.to_ascii_lowercase())
            .cloned()
    }

    pub fn script_exists(&self, sha: &str) -> bool {
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&sha.to_ascii_lowercase())
    }

    pub fn script_flush(&self) {
        self.scripts.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn script_count(&self) -> usize {
        self.scripts.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn insert_plan(&self, key: u64, plan: Arc<CompiledPlan>) {
        let mut cache = self.cache.write().unwrap_or_else(|e| e.into_inner());
        if let std::collections::hash_map::Entry::Occupied(mut e) = cache.map.entry(key) {
            e.insert(plan);
            return;
        }
        if cache.map.len() >= CACHE_LIMIT {
            if let Some(old) = cache.order.pop_front() {
                cache.map.remove(&old);
                self.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
        cache.map.insert(key, plan);
        cache.order.push_back(key);
    }

    /// Lower/optimize a parsed SQL statement and compile a shape-cached plan.
    pub fn compile_sql(&self, sql: &str, stmt: &ast::Stmt) -> SqlResult<Arc<CompiledPlan>> {
        let key = sql_cache_key(sql);
        if let Some(plan) = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(&key)
            .cloned()
        {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(plan);
        }
        if sql.trim().is_empty() {
            return Err(MysqlError::syntax("empty SQL statement"));
        }
        let lowered = validate_stmt_exprs(stmt)?;
        let folded = if stmt_has_foldable(stmt) { fold_stmt(stmt) } else { stmt.clone() };
        let kind = if stmt_has_write(&folded) {
            PlanKind::SqlWrite
        } else {
            PlanKind::SqlRead
        };
        let plan = Arc::new(CompiledPlan {
            key,
            kind,
            ops: vec![IrOp::SqlShape(kind, lowered)],
            lowered_exprs: lowered,
        });
        self.insert_plan(key, plan.clone());
        self.compiles.fetch_add(1, Ordering::Relaxed);
        Ok(plan)
    }

    /// Compile a fast-path SQL shape (server fast backend executes to Storage).
    pub fn compile_fast_sql(&self, sql: &str) -> SqlResult<Arc<CompiledPlan>> {
        let key = fast_cache_key(sql);
        if let Some(plan) = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(&key)
            .cloned()
        {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(plan);
        }
        if sql.trim().is_empty() {
            return Err(MysqlError::syntax("empty SQL statement"));
        }
        let plan = Arc::new(CompiledPlan {
            key,
            kind: PlanKind::SqlFast,
            ops: vec![IrOp::FastSql(0)],
            lowered_exprs: 0,
        });
        self.insert_plan(key, plan.clone());
        self.compiles.fetch_add(1, Ordering::Relaxed);
        Ok(plan)
    }

    /// Execute a server fast-path SQL stored-plan backend through the IR VM.
    /// A thread-local last-plan key avoids global cache locks and shape hashing
    /// state-machine work from affecting the per-connection hot path on repeats.
    pub fn execute_fast<T>(&self, sql: &str, backend: impl FnOnce() -> T) -> SqlResult<T> {
        let key = fast_cache_key(sql);
        let cur = (self.id, key);
        let hot = LAST_FAST.with(|c| c.get() == Some(cur));
        if hot {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            let _plan = self.compile_fast_sql(sql)?;
            LAST_FAST.with(|c| c.set(Some(cur)));
        }
        self.executions.fetch_add(1, Ordering::Relaxed);
        Ok(backend())
    }

    /// Compile (or hit shape cache) and execute a SQL AST plan via the VM backend.
    pub fn execute_sql<E: SqlExecutor>(
        &self,
        sql: &str,
        stmt: ast::Stmt,
        backend: &mut E,
    ) -> SqlResult<E::Outcome> {
        let plan = self.compile_sql(sql, &stmt)?;
        self.executions.fetch_add(1, Ordering::Relaxed);
        let use_folded = stmt_has_foldable(&stmt);
        let folded = if use_folded { Some(fold_stmt(&stmt)) } else { None };
        let stmt_ref = folded.as_ref().unwrap_or(&stmt);
        for op in &plan.ops {
            if let IrOp::SqlShape(_, _) = op {
                return backend.execute_ast(stmt_ref);
            }
        }
        Err(MysqlError::new(1105, "HY000", "ir: compiled SQL plan has no executable op"))
    }

    /// Compile a KV command to bytecode metadata and cache it by command shape.
    pub fn compile_kv(&self, cmd: &KvCommand) -> Arc<CompiledPlan> {
        let key = kv_cache_key(cmd);
        if let Some(plan) = self
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(&key)
            .cloned()
        {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return plan;
        }
        let plan = Arc::new(CompiledPlan {
            key,
            kind: PlanKind::Kv,
            ops: vec![IrOp::Kv(cmd.opcode(), cmd.arity())],
            lowered_exprs: 0,
        });
        self.insert_plan(key, plan.clone());
        self.compiles.fetch_add(1, Ordering::Relaxed);
        plan
    }

    /// Compile and execute a KV command through the compiled IR VM plan.
    pub fn execute_kv(&self, store: &mut dyn KvStore, cmd: KvCommand) -> SqlResult<RespValue> {
        let plan = self.compile_kv(&cmd);
        self.executions.fetch_add(1, Ordering::Relaxed);
        let opcode = plan.ops.iter().find_map(|op| match op {
            IrOp::Kv(op, _) => Some(*op),
            _ => None,
        }).ok_or_else(|| MysqlError::new(1105, "HY000", "ir: compiled KV plan has no op"))?;
        execute_kv_with_opcode(store, &cmd, opcode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yasql_sql::ast::{BinOp, Expr, SelectItem, SelectStmt, Stmt};
    use crate::ir::IrExpr;
    use crate::kv::KvEntry;
    use yasql_core::types::Value;

    fn select_stmt(expr: Expr) -> Stmt {
        Stmt::Select(SelectStmt {
            ctes: vec![],
            set_ops: vec![],
            left_branch: None,
            items: vec![SelectItem::Expr(expr, None)],
            distinct: false,
            calc_found_rows: false,
            table: None,
            derived: None,
            values: None,
            table_alias: None,
            table_alias_cols: vec![],
            joins: vec![],
            filter: None,
            order: vec![],
            limit: None,
            offset: 0,
            limit_param: None,
            offset_param: None,
            group_by: vec![],
            having: None,
            into: None,
            lock: None,
        })
    }

    struct FakeSql {
        calls: usize,
        folded_ok: bool,
    }

    impl SqlExecutor for FakeSql {
        type Outcome = usize;
        fn execute_ast(&mut self, stmt: &ast::Stmt) -> SqlResult<usize> {
            self.calls += 1;
            if let Stmt::Update { sets, .. } = stmt {
                if let Some((_, Expr::Lit(Value::Int(3)))) = sets.first() {
                    self.folded_ok = true;
                }
            }
            Ok(self.calls)
        }
    }

    #[derive(Default)]
    struct MemKv {
        map: HashMap<String, KvEntry>,
    }

    impl KvStore for MemKv {
        fn get_raw(&mut self, key: &[u8]) -> SqlResult<Option<KvEntry>> {
            Ok(self.map.get(&String::from_utf8_lossy(key).into_owned()).cloned())
        }
        fn set_raw(&mut self, key: &[u8], value: Vec<u8>, expire_at_ms: Option<i64>) -> SqlResult<()> {
            self.map.insert(String::from_utf8_lossy(key).into_owned(), KvEntry { value, expire_at_ms });
            Ok(())
        }
        fn del_raw(&mut self, key: &[u8]) -> SqlResult<bool> {
            Ok(self.map.remove(&String::from_utf8_lossy(key).into_owned()).is_some())
        }
        fn scan_raw(&mut self, cursor: u64, count: usize) -> SqlResult<crate::KvScanResult> {
            let mut keys: Vec<_> = self.map.keys().cloned().collect();
            keys.sort();
            let start = cursor as usize;
            if start >= keys.len() {
                return Ok((0, Vec::new()));
            }
            let end = (start + count.max(1)).min(keys.len());
            let next = if end < keys.len() { end as u64 } else { 0 };
            let items = keys[start..end]
                .iter()
                .map(|k| (k.as_bytes().to_vec(), self.map[k].clone()))
                .collect();
            Ok((next, items))
        }
        fn flush_db(&mut self) -> SqlResult<()> {
            self.map.clear();
            Ok(())
        }
    }

    #[test]
    fn ir_expr_folds_constants_and_validates() {
        let expr = IrExpr::Bin(
            BinOp::Add,
            Box::new(IrExpr::Lit(Value::Int(1))),
            Box::new(IrExpr::Bin(
                BinOp::Mul,
                Box::new(IrExpr::Lit(Value::Int(2))),
                Box::new(IrExpr::Lit(Value::Int(3))),
            )),
        );
        expr.validate().unwrap();
        assert_eq!(expr.fold().unwrap(), IrExpr::Lit(Value::Int(7)));
    }

    #[test]
    fn sql_compile_folds_caches_and_propagates_errors() {
        let rt = IrRuntime::new();
        let folded_expr = Expr::Bin(
            Box::new(Expr::Lit(Value::Int(1))),
            BinOp::Add,
            Box::new(Expr::Lit(Value::Int(2))),
        );
        let stmt = Stmt::Update { table: "t".into(), sets: vec![("x".into(), folded_expr)], filter: None, order_by: Vec::new(), limit: None };
        let mut backend = FakeSql { calls: 0, folded_ok: false };
        assert_eq!(rt.execute_sql("UPDATE t SET x = 1 + 2", stmt, &mut backend).unwrap(), 1);
        assert!(backend.folded_ok);
        let stmt2 = Stmt::Update { table: "t".into(), sets: vec![("x".into(), Expr::Lit(Value::Int(9)))], filter: None, order_by: Vec::new(), limit: None };
        assert_eq!(rt.execute_sql("UPDATE t SET x = 1 + 2", stmt2, &mut backend).unwrap(), 2);
        assert_eq!(backend.calls, 2);
        let stats = rt.stats();
        assert_eq!(stats.compiles, 1);
        assert_eq!(stats.cache_hits, 1);
        assert_eq!(stats.executions, 2);
        assert_eq!(rt.cache_len(), 1);

        struct ErrSql;
        impl SqlExecutor for ErrSql {
            type Outcome = ();
            fn execute_ast(&mut self, _stmt: &ast::Stmt) -> SqlResult<()> {
                Err(MysqlError::new(1064, "42000", "syntax"))
            }
        }
        let err = rt
            .execute_sql("SELECT bad", select_stmt(Expr::Lit(Value::Int(1))), &mut ErrSql)
            .unwrap_err();
        assert_eq!(err.code, 1064);
        let empty = rt.execute_sql("   ", select_stmt(Expr::Lit(Value::Int(1))), &mut backend).unwrap_err();
        assert_eq!(empty.code, 1064);
    }


    #[test]
    fn ir_lowering_validates_and_shape_cache_reuses_plan_without_stale_values() {
        let rt = IrRuntime::new();
        let expr = Expr::Bin(
            Box::new(Expr::Lit(Value::Int(1))),
            BinOp::Add,
            Box::new(Expr::Lit(Value::Int(2))),
        );
        let lowered = crate::ir::lower_expr(&expr).expect("lowering supported expr");
        lowered.validate().unwrap();
        assert_eq!(lowered.fold().unwrap(), IrExpr::Lit(Value::Int(3)));
        let plan = rt.compile_sql("SELECT 1 + 2", &select_stmt(expr.clone())).unwrap();
        assert!(plan.lowered_exprs >= 1, "compiler must lower/validate expressions");
        struct EchoSql;
        impl SqlExecutor for EchoSql {
            type Outcome = String;
            fn execute_ast(&mut self, stmt: &ast::Stmt) -> SqlResult<String> {
                Ok(format!("{:?}", stmt))
            }
        }
        let mut backend = EchoSql;
        let out1 = rt.execute_sql("UPDATE t SET x = 1 + 2", Stmt::Update { table: "t".into(), sets: vec![("x".into(), expr)], filter: None, order_by: Vec::new(), limit: None }, &mut backend).unwrap();
        let out2 = rt.execute_sql("UPDATE t SET x = 9 + 0", Stmt::Update { table: "t".into(), sets: vec![("x".into(), Expr::Bin(Box::new(Expr::Lit(Value::Int(9))), BinOp::Add, Box::new(Expr::Lit(Value::Int(0)))))], filter: None, order_by: Vec::new(), limit: None }, &mut backend).unwrap();
        assert!(out1.contains("Int(3)"), "out1={out1}");
        assert!(out2.contains("Int(9)"), "shape cache must not reuse stale AST literal: {out2}");
        let stats = rt.stats();
        assert!(stats.cache_hits >= 1, "{stats:?}");
    }

    #[test]
    fn kv_vm_executes_commands_and_caches_by_shape() {
        let rt = IrRuntime::new();
        let mut store = MemKv::default();
        let cmd = |parts: &[&str]| KvCommand::from_args(&parts.iter().map(|s| s.as_bytes().to_vec()).collect::<Vec<_>>()).unwrap();
        assert!(matches!(rt.execute_kv(&mut store, cmd(&["PING"])).unwrap(), RespValue::Simple(_)));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["SET", "k", "v"])).unwrap(), RespValue::ok());
        assert_eq!(rt.execute_kv(&mut store, cmd(&["GET", "k"])).unwrap(), RespValue::Bulk(Some(b"v".to_vec())));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["INCR", "n"])).unwrap(), RespValue::Integer(1));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["DECR", "n"])).unwrap(), RespValue::Integer(0));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["HSET", "h", "f", "1"])).unwrap(), RespValue::Integer(1));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["HGET", "h", "f"])).unwrap(), RespValue::Bulk(Some(b"1".to_vec())));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["SADD", "s", "a", "b"])).unwrap(), RespValue::Integer(2));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["LPUSH", "l", "a"])).unwrap(), RespValue::Integer(1));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["RPUSH", "l", "b"])).unwrap(), RespValue::Integer(2));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["LRANGE", "l", "0", "-1"])).unwrap(), RespValue::Array(Some(vec![RespValue::Bulk(Some(b"a".to_vec())), RespValue::Bulk(Some(b"b".to_vec()))])));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["EXPIRE", "k", "10"])).unwrap(), RespValue::Integer(1));
        assert!(matches!(rt.execute_kv(&mut store, cmd(&["TTL", "k"])).unwrap(), RespValue::Integer(v) if v >= 0));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["TYPE", "h"])).unwrap(), RespValue::Simple("hash".into()));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["DEL", "k", "h"])).unwrap(), RespValue::Integer(2));
        assert_eq!(rt.execute_kv(&mut store, cmd(&["DBSIZE"])).unwrap(), RespValue::Integer(3));
        let stats = rt.stats();
        assert!(stats.compiles >= 1);
        assert!(stats.executions >= 10);
        assert!(stats.cache_hits >= 1, "expected KV shape cache hits, stats={:?}", stats);
        assert!(KvCommand::from_args(&[b"GET".to_vec()]).is_err());
        assert!(matches!(KvCommand::from_args(&[b"NOPE".to_vec()]), Err(ref e) if e.contains("unknown command")));
    }
}
