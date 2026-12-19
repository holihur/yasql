//! Pluggable storage layer.
//!
//! The SQL executor in [`crate::sql::engine`] only ever talks to the
//! [`Storage`] trait: it resolves schemas, scans rows, and submits explicit
//! row-level mutations. Storage implementations own every detail of how those
//! rows are kept, indexed, locked and made durable.
//!
//! Two implementations are planned:
//!
//! * [`memory::MemoryStorage`] — volatile, used for tests and `--storage memory`.
//! * `wal::WalStorage` (t1 of the v1.0 milestone) — crash-safe WAL + snapshot.
//!
//! Because the trait is row/`RowId`-oriented and mutations are expressed as
//! concrete `(row id, column index, value)` changes, a WAL engine can log and
//! replay exactly the operations the executor requested without re-parsing SQL.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use yasql_core::types::{parse_i64, Column, ForeignKey, IsolationLevel, MysqlError, SqlResult, Value};

pub mod locks;
pub mod conformance;
pub mod kv;
pub mod state;
pub mod record;

pub use locks::{DbLockMode, GapBound};
pub use kv::{KvBatchOp, KvCondition, KvEntry, KvRecord, KvScanPage, KvStorage, KV_STORAGE_TABLE};

thread_local! {
    static DIRTY_VIEW_CONN: Cell<Option<u32>> = const { Cell::new(None) };
}

pub fn set_dirty_view_conn(conn: Option<u32>) {
    DIRTY_VIEW_CONN.with(|c| c.set(conn));
}

pub fn dirty_view_conn() -> Option<u32> {
    DIRTY_VIEW_CONN.with(|c| c.get())
}


/// Stable row identity within a table. Never reused after a delete.
pub type RowId = u64;

/// Table definition as known to the storage layer.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexDef {
    pub name: String,
    pub columns: Vec<usize>,
    pub unique: bool,
    /// Optional key prefix length (in characters/bytes) per indexed column.
    pub prefixes: Vec<Option<u32>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<Column>,
    /// Unique constraint groups as column indices (single-column constraints
    /// are groups of length one). The primary key is derived from the column
    /// flags instead of being duplicated here.
    pub uniques: Vec<Vec<usize>>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Explicit indexes (CREATE INDEX / CREATE UNIQUE INDEX), in creation order.
    pub indexes: Vec<IndexDef>,
    /// Table-level COMMENT text.
    pub comment: String,
    /// Table-level default charset/collation (empty = server default).
    pub charset: String,
    pub collation: String,
}

impl TableSchema {
    pub fn new(name: &str, columns: Vec<Column>) -> TableSchema {
        TableSchema {
            name: name.to_string(),
            columns,
            uniques: Vec::new(),
            foreign_keys: Vec::new(),
            indexes: Vec::new(),
            comment: String::new(),
            charset: "utf8mb4".to_string(),
            collation: "utf8mb4_0900_bin".to_string(),
        }
    }

    pub fn with_comment(mut self, comment: String) -> TableSchema {
        self.comment = comment;
        self
    }

    pub fn with_uniques(mut self, uniques: Vec<Vec<usize>>) -> TableSchema {
        self.uniques = uniques;
        self
    }

    pub fn with_foreign_keys(mut self, fks: Vec<ForeignKey>) -> TableSchema {
        self.foreign_keys = fks;
        self
    }

    pub fn with_indexes(mut self, indexes: Vec<IndexDef>) -> TableSchema {
        self.indexes = indexes;
        self
    }

    /// Primary key + UNIQUE constraints declared in the table definition.
    pub fn constraint_groups(&self) -> Vec<(String, Vec<usize>)> {
        let mut out = Vec::new();
        let pk: Vec<usize> = self
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.primary_key)
            .map(|(i, _)| i)
            .collect();
        if !pk.is_empty() {
            out.push(("PRIMARY".to_string(), pk));
        }
        for (i, group) in self.uniques.iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            let _ = i;
            let label = group
                .first()
                .and_then(|c| self.columns.get(*c))
                .map(|c| c.name.to_string())
                .unwrap_or_else(|| format!("uk_{}", i + 1));
            out.push((label, group.clone()));
        }
        out
    }

    /// Every enforced unique key: declared constraints plus explicit UNIQUE
    /// indexes. Used by unique validation/index maintenance.
    pub fn unique_groups(&self) -> Vec<(String, Vec<usize>)> {
        let mut out = self.constraint_groups();
        for idx in &self.indexes {
            if idx.unique {
                out.push((idx.name.clone(), idx.columns.clone()));
            }
        }
        out
    }

    /// Every index usable by the optimizer: constraints first, then explicit
    /// indexes. `(name, columns, unique)`.
    pub fn lookup_indexes(&self) -> Vec<(String, Vec<usize>, bool)> {
        let mut out: Vec<(String, Vec<usize>, bool)> = self
            .constraint_groups()
            .into_iter()
            .map(|(name, cols)| (name, cols, true))
            .collect();
        for idx in &self.indexes {
            out.push((idx.name.clone(), idx.columns.clone(), idx.unique));
        }
        out
    }

    /// True when `idx` participates in a single-column unique constraint.
    pub fn column_is_unique(&self, idx: usize) -> bool {
        self.uniques.iter().any(|g| g.len() == 1 && g[0] == idx)
            || self
                .indexes
                .iter()
                .any(|ix| ix.unique && ix.columns.len() == 1 && ix.columns[0] == idx && ix.prefixes.iter().all(|p| p.is_none()))
    }

    /// True when `idx` participates in a multi-column unique constraint.
    pub fn column_is_part_of_multi_unique(&self, idx: usize) -> bool {
        self.uniques.iter().any(|g| g.len() > 1 && g.contains(&idx))
            || self
                .indexes
                .iter()
                .any(|ix| ix.unique && ix.columns.len() > 1 && ix.columns.contains(&idx) && ix.prefixes.iter().all(|p| p.is_none()))
    }

    pub fn find_column(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn auto_increment_column(&self) -> Option<usize> {
        self.columns.iter().position(|c| c.auto_increment)
    }

    /// Number of bytes a row of this table roughly costs, for statistics.
    pub fn row_width(&self) -> usize {
        self.columns.len() * 8
    }
}

/// A row as returned by a scan, together with its identity.
#[derive(Debug, Clone)]
pub struct StoredRow {
    pub id: RowId,
    pub values: Vec<Value>,
}

impl StoredRow {
    pub fn new(id: RowId, values: Vec<Value>) -> StoredRow {
        StoredRow { id, values }
    }
}

#[derive(Debug, Clone)]
pub struct InsertOutcome {
    pub row_ids: Vec<RowId>,
    /// Value of the auto-increment column for each inserted row (empty when
    /// the table has no auto-increment column).
    pub auto_ids: Vec<i64>,
}

/// True when a column value triggers auto-increment allocation (missing, NULL,
/// or 0), matching MySQL's `NO_AUTO_VALUE_ON_ZERO` default-off behaviour.
pub fn needs_auto_value(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(v) => v.is_null() || matches!(v, Value::Int(0)),
    }
}

impl InsertOutcome {
    pub fn affected(&self) -> u64 {
        self.row_ids.len() as u64
    }
}

/// A stored view definition (query SQL is kept in normalised token form).
#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    /// `None` means `*` (all databases).
    pub db: Option<String>,
    pub table: Option<String>,
    pub privileges: Vec<String>,
    pub grant_option: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UserDef {
    pub name: String,
    pub host: String,
    pub password: String,
    pub grants: Vec<Grant>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewDef {
    pub name: String,
    pub columns: Vec<String>,
    pub query_sql: String,
}

/// A row trigger definition. `body_sql` is a single statement or BEGIN..END block.
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerDef {
    pub name: String,
    pub table: String,
    pub timing: String,
    pub event: String,
    pub body_sql: String,
}

/// A stored procedure/function definition.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutineDef {
    pub name: String,
    pub kind: String,
    pub params_sql: String,
    pub returns_sql: Option<String>,
    pub body_sql: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    Memory,
    Wal,
    FastWal,
}

impl StorageKind {
    pub fn parse(s: &str) -> Option<StorageKind> {
        match s.to_ascii_lowercase().as_str() {
            "memory" | "mem" | "volatile" => Some(StorageKind::Memory),
            "wal" | "disk" | "persistent" => Some(StorageKind::Wal),
            "wal-fast" | "wal_fast" | "fast" => Some(StorageKind::FastWal),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            StorageKind::Memory => "memory",
            StorageKind::Wal => "wal",
            StorageKind::FastWal => "wal-fast",
        }
    }
}

/// One table's contribution to a transaction commit.
#[derive(Debug, Clone)]
pub struct TableCommit {
    pub schema: TableSchema,
    /// The table is created by this transaction.
    pub create: bool,
    /// The table is dropped by this transaction.
    pub drop: bool,
    pub insert: Vec<(RowId, Vec<Value>)>,
    pub update: Vec<(RowId, Vec<(usize, Value)>)>,
    pub delete: Vec<RowId>,
}

impl TableCommit {
    pub fn is_empty(&self) -> bool {
        !self.create && !self.drop && self.insert.is_empty() && self.update.is_empty() && self.delete.is_empty()
    }
}

/// Hashable projection of a value, used for unique-key comparisons.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum KeyPart {
    Int(i64),
    Double(u64),
    Str(String),
    Bytes(Vec<u8>),
    Null,
}

impl PartialOrd for KeyPart {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KeyPart {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        use KeyPart::*;
        match (self, other) {
            (Null, Null) => Ordering::Equal,
            (Null, _) => Ordering::Less,
            (_, Null) => Ordering::Greater,
            (Int(a), Int(b)) => a.cmp(b),
            (Double(a), Double(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
            (Str(a), Str(b)) => a.cmp(b),
            (Int(a), Double(b)) => (*a as f64).total_cmp(&f64::from_bits(*b)),
            (Double(a), Int(b)) => f64::from_bits(*a).total_cmp(&(*b as f64)),
            (Bytes(a), Bytes(b)) => a.cmp(b),
            (Int(_), Str(_)) | (Double(_), Str(_)) => Ordering::Less,
            (Str(_), Int(_)) | (Str(_), Double(_)) => Ordering::Greater,
            (Int(_), Bytes(_)) | (Double(_), Bytes(_)) | (Str(_), Bytes(_)) => Ordering::Less,
            (Bytes(_), Int(_)) | (Bytes(_), Double(_)) | (Bytes(_), Str(_)) => Ordering::Greater,
        }
    }
}

pub fn key_part(v: &Value) -> KeyPart {
    match v {
        Value::Null => KeyPart::Null,
        Value::Int(i) => KeyPart::Int(*i),
        Value::Double(d) => KeyPart::Double(d.to_bits()),
        Value::Decimal(digits, scale) => KeyPart::Str(yasql_core::types::format_decimal(*digits, *scale)),
        Value::Str(s) => KeyPart::Str(s.clone()),
        Value::Bytes(b) => KeyPart::Bytes(b.clone()),
    }
}

/// Key part honoring an explicit column collation (empty/default keeps bytes).
pub fn key_part_for_schema_col(schema: &TableSchema, col: usize, v: &Value) -> KeyPart {
    let coll = schema
        .columns
        .get(col)
        .map(|c| c.collation.as_ref())
        .unwrap_or("");
    key_part_collated(v, coll)
}

pub fn key_part_collated(v: &Value, collation: &str) -> KeyPart {
    if collation.is_empty() {
        return key_part(v);
    }
    match v {
        Value::Str(s) => match yasql_core::charset::normalize_collation(s, collation) {
            Ok(norm) => KeyPart::Str(norm),
            Err(_) => key_part(v),
        },
        _ => key_part(v),
    }
}

pub fn explicit_prefixes_for_cols(
    schema: &TableSchema,
    cols: &[usize],
    unique_only: bool,
) -> Vec<Option<u32>> {
    if let Some(idx) = schema.indexes.iter().find(|ix| {
        ix.columns == cols
            && (!unique_only || ix.unique)
            && ix.prefixes.iter().any(|p| p.is_some())
    }) {
        let mut p = idx.prefixes.clone();
        p.resize(cols.len(), None);
        return p;
    }
    vec![None; cols.len()]
}

pub fn truncate_prefix_value(v: &Value, prefix: Option<u32>) -> Value {
    let Some(n) = prefix else { return v.clone() };
    match v {
        Value::Str(s) => Value::Str(s.chars().take(n as usize).collect()),
        Value::Bytes(b) => Value::Bytes(b.iter().copied().take(n as usize).collect()),
        other => other.clone(),
    }
}

pub fn key_part_for_schema_col_prefix(
    schema: &TableSchema,
    col: usize,
    v: &Value,
    prefix: Option<u32>,
) -> KeyPart {
    let coll = schema
        .columns
        .get(col)
        .map(|c| c.collation.as_ref())
        .unwrap_or("");
    let tv = truncate_prefix_value(v, prefix);
    key_part_collated(&tv, coll)
}

pub fn unique_key_for_schema_prefixed(
    schema: &TableSchema,
    row: &[Value],
    cols: &[usize],
    prefixes: &[Option<u32>],
) -> Option<Vec<KeyPart>> {
    let mut key = Vec::with_capacity(cols.len());
    for (i, &c) in cols.iter().enumerate() {
        let part = key_part_for_schema_col_prefix(
            schema,
            c,
            row.get(c).unwrap_or(&Value::Null),
            prefixes.get(i).copied().flatten(),
        );
        if part == KeyPart::Null {
            return None;
        }
        key.push(part);
    }
    Some(key)
}

pub fn unique_key_for_schema(
    schema: &TableSchema,
    row: &[Value],
    cols: &[usize],
) -> Option<Vec<KeyPart>> {
    let prefixes = explicit_prefixes_for_cols(schema, cols, true);
    unique_key_for_schema_prefixed(schema, row, cols, &prefixes)
}

pub fn index_key_for_schema(
    schema: &TableSchema,
    row: &[Value],
    cols: &[usize],
) -> Vec<KeyPart> {
    let prefixes = explicit_prefixes_for_cols(schema, cols, false);
    cols.iter()
        .enumerate()
        .map(|(i, &c)| {
            key_part_for_schema_col_prefix(
                schema,
                c,
                row.get(c).unwrap_or(&Value::Null),
                prefixes.get(i).copied().flatten(),
            )
        })
        .collect()
}

/// NULL key parts never conflict in a unique index (MySQL semantics).
pub fn unique_key(row: &[Value], cols: &[usize]) -> Option<Vec<KeyPart>> {
    let mut key = Vec::with_capacity(cols.len());
    for c in cols {
        let part = key_part(row.get(*c).unwrap_or(&Value::Null));
        if part == KeyPart::Null {
            return None;
        }
        key.push(part);
    }
    Some(key)
}

pub fn duplicate_error(table: &str, label: &str, row: &[Value], cols: &[usize]) -> MysqlError {
    let shown: Vec<String> = cols
        .iter()
        .map(|c| row.get(*c).and_then(|v| v.to_text()).unwrap_or_default())
        .collect();
    MysqlError::new(
        1062,
        "23000",
        format!(
            "Duplicate entry '{}' for key '{}.{}'",
            shown.join("-"),
            table,
            label
        ),
    )
}

/// Check every unique/primary key of `rows` (already the final state).
pub fn validate_unique_state(
    schema: &TableSchema,
    rows: &BTreeMap<RowId, Vec<Value>>,
) -> SqlResult<()> {
    for (label, cols) in schema.unique_groups() {
        let mut seen: HashMap<Vec<KeyPart>, RowId> = HashMap::new();
        for (id, row) in rows {
            if let Some(k) = unique_key_for_schema(schema, row, &cols) {
                if seen.insert(k, *id).is_some() {
                    return Err(duplicate_error(&schema.name, &label, row, &cols));
                }
            }
        }
    }
    Ok(())
}

/// Deferred acknowledgement for accepted writes: `(affected_rows, last_insert_id)`.
pub type InsertAck = Box<dyn FnOnce(SqlResult<(u64, u64)>) + Send>;

/// Phase gate: readers may run while the WAL applier waits on fdatasync, and
/// are paused during the short commit/ACK roundtrip so the writer critical
/// path is not delayed on small hosts.
#[derive(Debug)]
pub struct ReaderGate {
    open: std::sync::atomic::AtomicBool,
    lock: std::sync::Mutex<()>,
    cv: std::sync::Condvar,
}

impl Default for ReaderGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ReaderGate {
    pub fn new() -> ReaderGate {
        ReaderGate {
            open: std::sync::atomic::AtomicBool::new(true),
            lock: std::sync::Mutex::new(()),
            cv: std::sync::Condvar::new(),
        }
    }
    pub fn wait(&self) {
        if self.open.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while !self.open.load(std::sync::atomic::Ordering::Acquire) {
            let (g, _) = self
                .cv
                .wait_timeout(guard, std::time::Duration::from_millis(5))
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if !self.open.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
        }
    }
    pub fn open(&self) {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.open.store(true, std::sync::atomic::Ordering::Release);
        self.cv.notify_all();
    }
    pub fn close(&self) {
        self.open.store(false, std::sync::atomic::Ordering::Release);
    }
    pub fn is_open(&self) -> bool {
        self.open.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// The contract every storage engine must satisfy.
///
/// All methods take `&self`: implementations are responsible for their own
/// internal synchronisation (`RwLock`, `Mutex`, lock-free structures, ...).
/// Consequences the executor relies on:
///
/// * `scan` returns rows ordered by ascending [`RowId`].
/// * `update`/`delete` silently skip ids that no longer exist (a concurrent
///   delete may have won the race); the returned count is the number of rows
///   actually changed.
/// * `allocate_auto_ids` reserves a contiguous block of auto-increment values;
///   the counter is durable in the same way as the rows.
pub trait Storage: Send + Sync {
    fn kind(&self) -> StorageKind;

    /// All tables, ordered by name (case-insensitive).
    fn list_tables(&self) -> Vec<TableSchema>;

    fn schema(&self, table: &str) -> Option<TableSchema>;
    /// Shared schema reference; avoids cloning metadata on hot read paths.
    fn schema_arc(&self, table: &str) -> Option<Arc<TableSchema>> {
        self.schema(table).map(Arc::new)
    }

    /// Create an empty table. Returns `ERROR 1050` when it already exists.
    fn create_table(&self, schema: TableSchema) -> SqlResult<()>;

    /// Replace a table schema (used by ALTER TABLE ADD/DROP FOREIGN KEY).
    fn alter_table(&self, schema: TableSchema) -> SqlResult<()>;

    /// Drop a table. Returns `ERROR 1051` when it does not exist.
    fn drop_table(&self, table: &str) -> SqlResult<()>;

    /// Remove all rows and reset the auto-increment counter.
    fn truncate(&self, table: &str) -> SqlResult<()>;

    /// Full scan, ordered by row id.
    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>>;

    /// Incremental row-id range scan used by the generic KV cursor.
    fn scan_from(&self, table: &str, start: RowId, limit: usize) -> SqlResult<Vec<StoredRow>> {
        let mut out = Vec::new();
        for row in self.scan(table)? {
            if row.id < start { continue; }
            if out.len() >= limit { break; }
            out.push(row);
        }
        Ok(out)
    }

    fn insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome>;

    /// Insert rows, assigning auto-increment values for rows whose `auto_col`
    /// is missing/NULL/0. Durable engines override this to commit the
    /// allocation and the rows in a single record/fsync.
    fn insert_auto(
        &self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
    ) -> SqlResult<InsertOutcome> {
        let mut rows = rows;
        let mut auto_ids = Vec::with_capacity(rows.len());
        let mut row_ids = Vec::new();
        for mut r in rows.drain(..) {
            if needs_auto_value(r.get(auto_col)) {
                let id = self.allocate_auto_ids(table, 1)?.into_iter().next().unwrap_or(1);
                if let Some(slot) = r.get_mut(auto_col) {
                    *slot = Value::Int(id);
                }
            }
            let val = r.get(auto_col).and_then(crate::value_i64).unwrap_or(0);
            auto_ids.push(val);
            let mut out = self.insert(table, vec![r])?;
            row_ids.append(&mut out.row_ids);
        }
        Ok(InsertOutcome { row_ids, auto_ids })
    }

    /// Apply partial column updates: `(row id, [(column index, value)])`.
    fn update(&self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64>;

    /// Apply an update only if no target row has a version newer than
    /// `snapshot_ts`; otherwise fail with ERROR 1213 so the caller can retry.
    fn update_checked(
        &self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        snapshot_ts: u64,
    ) -> SqlResult<u64> {
        let _ = snapshot_ts;
        self.update(table, changes)
    }

    /// Enqueue an auto-increment insert whose acknowledgement is delivered by
    /// the engine's commit pipeline via `ack` (used by the specialized engine
    /// to avoid blocking the connection thread until commit). Returns
    /// `Ok(false)` when unsupported (caller falls back to `insert_auto`).
    fn insert_auto_deferred(
        &self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
        ack: InsertAck,
    ) -> SqlResult<bool> {
        let _ = (table, rows, auto_col, ack);
        Ok(false)
    }

    /// Single-row deferred auto-increment insert. `auto_only` is true when the
    /// caller verified the auto column will be engine-assigned and the table
    /// has no uniqueness constraints beyond a single auto-increment primary key.
    fn insert_auto_row_deferred(
        &self,
        table: &str,
        row: Vec<Value>,
        auto_col: usize,
        auto_only: bool,
        ack: InsertAck,
    ) -> SqlResult<bool> {
        let _ = auto_only;
        self.insert_auto_deferred(table, vec![row], auto_col, ack)
    }

    fn supports_deferred_insert(&self) -> bool {
        false
    }

    /// Optional reader phase gate (fast WAL commit path).
    fn reader_gate(&self) -> Option<&std::sync::Arc<ReaderGate>> {
        None
    }

    /// Deferred-ack variant of `increment_by_unique`.
    fn increment_by_unique_deferred(
        &self,
        table: &str,
        key_cols: &[usize],
        key_values: &[Value],
        increments: &[(usize, i64)],
        ack: Box<dyn FnOnce(SqlResult<u64>) + Send>,
    ) -> SqlResult<bool> {
        let _ = (table, key_cols, key_values, increments, ack);
        Ok(false)
    }

    fn supports_deferred_increment(&self) -> bool {
        false
    }

    /// Optimistically add integer deltas to an existing row selected by a
    /// unique key, applying against the latest committed value. Returns
    /// `Ok(None)` when the engine does not support this fast path.
    fn increment_by_unique(
        &self,
        table: &str,
        key_cols: &[usize],
        key_values: &[Value],
        increments: &[(usize, i64)],
    ) -> SqlResult<Option<u64>> {
        let _ = (table, key_cols, key_values, increments);
        Ok(None)
    }

    fn delete(&self, table: &str, ids: &[RowId]) -> SqlResult<u64>;

    /// Reserve `count` consecutive auto-increment values for `table`.
    fn allocate_auto_ids(&self, table: &str, count: usize) -> SqlResult<Vec<i64>>;
    /// Reserve `count` fresh row ids for a table. Engines override this with
    /// their atomic row-id allocator; the default is a best-effort fallback
    /// for custom test backends.
    fn allocate_row_ids(&self, table: &str, count: usize) -> SqlResult<Vec<RowId>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let start = self
            .scan(table)?
            .into_iter()
            .map(|r| r.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        Ok((start..start.saturating_add(count as u64)).collect())
    }
    /// Current next auto-increment value for a table (used when loading a
    /// transaction snapshot so deleted high ids are not reused).
    fn auto_counter(&self, table: &str) -> Option<i64> {
        let _ = table;
        None
    }

    // -- locking / isolation / uncommitted visibility ----------------------
    fn global_isolation(&self) -> IsolationLevel {
        IsolationLevel::RepeatableRead
    }
    fn set_global_isolation(&self, level: IsolationLevel) -> SqlResult<()> {
        let _ = level;
        Ok(())
    }
    fn set_uncommitted(&self, conn_id: u32, commits: &[TableCommit]) {
        let _ = (conn_id, commits);
    }
    fn clear_uncommitted(&self, conn_id: u32) {
        let _ = conn_id;
    }
    fn apply_uncommitted_overlay(&self, table: &str, viewer: u32, rows: &mut Vec<StoredRow>) {
        let _ = (table, viewer, rows);
    }
    fn lock_table(
        &self,
        conn_id: u32,
        table: &str,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        let _ = (conn_id, table, mode, wait_ms);
        Ok(())
    }
    fn lock_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        let _ = (conn_id, table, row, mode, wait_ms);
        Ok(())
    }
    fn probe_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.lock_row(conn_id, table, row, mode, wait_ms)
    }
    #[allow(clippy::too_many_arguments)]
    fn lock_gap(
        &self,
        conn_id: u32,
        table: &str,
        column: &str,
        lo: GapBound,
        hi: GapBound,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        let _ = (conn_id, table, column, lo, hi, mode, wait_ms);
        Ok(())
    }

    fn lock_insert_intention(
        &self,
        conn_id: u32,
        table: &str,
        column: &str,
        value: &KeyPart,
        wait_ms: u64,
    ) -> SqlResult<()> {
        let _ = (conn_id, table, column, value, wait_ms);
        Ok(())
    }

    fn lock_checkpoint(&self, conn_id: u32) -> u64 {
        let _ = conn_id;
        0
    }

    fn rollback_locks_to(&self, conn_id: u32, checkpoint: u64) {
        let _ = (conn_id, checkpoint);
    }

    fn release_locks(&self, conn_id: u32) {
        let _ = conn_id;
    }
    /// True when any persistent row/table lock exists. Storage engines that
    /// can answer this cheaply (specialized engines) let autocommit statements
    /// skip ephemeral lock manager operations when no lock is held.
    fn has_active_locks(&self) -> bool {
        true
    }
    /// Metadata/schema version when the engine can validate cached query plans
    /// cheaply; `None` disables plan caching.
    fn metadata_version(&self) -> Option<u64> {
        None
    }

    // -- databases / users / grants ----------------------------------------
    fn create_database(&self, name: &str, if_not_exists: bool) -> SqlResult<()>;
    fn create_database_charset(
        &self,
        name: &str,
        if_not_exists: bool,
        charset: &str,
        collation: &str,
    ) -> SqlResult<()> {
        let _ = (charset, collation);
        self.create_database(name, if_not_exists)
    }
    fn database_charset(&self, _name: &str) -> Option<(String, String)> {
        None
    }
    fn drop_database(&self, name: &str, if_exists: bool) -> SqlResult<()>;
    fn list_databases(&self) -> Vec<String>;
    fn database_exists(&self, name: &str) -> bool;
    fn create_user(&self, user: UserDef) -> SqlResult<()>;
    fn drop_user(&self, name: &str) -> SqlResult<()>;
    fn get_user(&self, name: &str) -> Option<UserDef>;
    fn list_users(&self) -> Vec<UserDef>;
    fn replace_user(&self, user: UserDef) -> SqlResult<()>;

    // -- views / triggers / routines ----------------------------------------
    fn create_view(&self, def: ViewDef) -> SqlResult<()>;
    fn replace_view(&self, def: ViewDef) -> SqlResult<()>;
    fn drop_view(&self, name: &str) -> SqlResult<()>;
    fn get_view(&self, name: &str) -> Option<ViewDef>;
    fn list_views(&self) -> Vec<ViewDef>;
    /// Cheap hint for read queries: false means no views exist so the engine
    /// can skip view materialisation lookups entirely.
    fn has_views(&self) -> bool {
        true
    }

    fn create_trigger(&self, def: TriggerDef) -> SqlResult<()>;
    fn drop_trigger(&self, name: &str) -> SqlResult<()>;
    fn list_triggers(&self) -> Vec<TriggerDef>;
    fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef>;
    fn has_triggers(&self, table: &str) -> bool {
        !self.triggers_for_table(table).is_empty()
    }

    fn has_fk_involvement(&self, table: &str) -> bool {
        let _ = table;
        false
    }

    /// True when autocommit DML on this table must be wrapped in an implicit
    /// transaction (triggers or foreign-key involvement may touch other tables).
    fn needs_implicit_txn(&self, table: &str) -> bool {
        self.has_triggers(table) || self.has_fk_involvement(table)
    }

    fn create_routine(&self, def: RoutineDef) -> SqlResult<()>;
    fn drop_routine(&self, name: &str, kind: &str) -> SqlResult<()>;
    fn get_routine(&self, name: &str, kind: &str) -> Option<RoutineDef>;
    fn list_routines(&self) -> Vec<RoutineDef>;

    // -- MVCC snapshot reads ------------------------------------------------
    /// Latest committed timestamp (0 for engines without versions).
    fn current_ts(&self) -> u64 {
        0
    }

    fn scan_at(&self, table: &str, snapshot: u64) -> SqlResult<Vec<StoredRow>> {
        let _ = snapshot;
        self.scan(table)
    }

    /// Snapshot scan that only materialises rows accepted by `pred`.
    fn scan_filtered_at(
        &self,
        table: &str,
        snapshot: u64,
        pred: &mut dyn FnMut(&[Value]) -> bool,
    ) -> SqlResult<Vec<StoredRow>> {
        let rows = self.scan_at(table, snapshot)?;
        Ok(rows.into_iter().filter(|r| pred(&r.values)).collect())
    }

    fn lookup_unique_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<RowId>> {
        let _ = snapshot;
        self.lookup_unique(table, cols, key)
    }

    fn get_row_at(&self, table: &str, id: RowId, snapshot: u64) -> SqlResult<Option<StoredRow>> {
        let _ = snapshot;
        self.get_row(table, id)
    }
    /// Lookup + fetch under one storage lock when supported.
    fn unique_row_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<StoredRow>> {
        match self.lookup_unique_at(table, cols, key, snapshot)? {
            Some(id) => self.get_row_at(table, id, snapshot),
            None => Ok(None),
        }
    }

    /// Visit the unique row for `key` without cloning it out of storage.
    /// Returns `None` when the engine does not support the callback path.
    fn visit_unique_row_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
        visit: &mut dyn FnMut(&[Value]) -> std::io::Result<()>,
    ) -> Option<std::io::Result<()>> {
        let _ = (table, cols, key, snapshot, visit);
        None
    }

    fn lookup_range_at(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let _ = snapshot;
        self.lookup_range(table, col, lo, hi)
    }

    fn lookup_index_eq_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let _ = (table, cols, values, snapshot);
        Ok(None)
    }

    fn lookup_index_range_at(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let _ = (table, cols, prefix_values, lo, hi, snapshot);
        Ok(None)
    }

    /// Ordered index entries `(row_id, partial_row_values)` at `snapshot`.
    /// `partial_row_values` has schema positions populated for indexed columns
    /// (others NULL), enabling covering scans and ICP without full row fetch.
    #[allow(clippy::too_many_arguments)]
    fn index_entries_at(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
        desc: bool,
    ) -> Option<Vec<(RowId, Vec<Value>)>> {
        let _ = (table, cols, prefix_values, lo, hi, snapshot, desc);
        None
    }

    /// Estimated/basic table row count used by the cost optimizer and EXPLAIN.
    /// Fast path for `WHERE <index cols> = ... ORDER BY <single PK> [ASC|DESC] LIMIT k`.
    /// Returns rows already ordered/truncated, or `None` when the engine cannot
    /// serve it directly (caller falls back to the generic scan/sort path).
    #[allow(clippy::too_many_arguments)]
    fn index_eq_topk_by_col_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
        order_col: usize,
        desc: bool,
        limit: usize,
    ) -> Option<Vec<StoredRow>> {
        let _ = (table, cols, values, snapshot, order_col, desc, limit);
        None
    }

    /// Fast path for `WHERE <index cols> = ... ORDER BY <single PK> [ASC|DESC] LIMIT k`.
    #[allow(clippy::too_many_arguments)]
    fn visit_eq_topk_by_col_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
        order_col: usize,
        desc: bool,
        limit: usize,
        visit: &mut dyn FnMut(&[Value]) -> std::io::Result<()>,
    ) -> Option<std::io::Result<()>> {
        let _ = (table, cols, values, snapshot, order_col, desc, limit, visit);
        None
    }

    fn table_row_count(&self, table: &str) -> u64 {
        self.row_count(table)
    }

    /// Track an active snapshot so GC keeps versions it can still see.
    fn register_snapshot(&self, ts: u64) {
        let _ = ts;
    }

    /// Open a read view and return its stable id. Engines with a read-view
    /// pool override this; the default keeps timestamp-keyed compatibility.
    fn open_read_view(&self, snapshot_ts: u64) -> u64 {
        self.register_snapshot(snapshot_ts);
        snapshot_ts
    }

    /// Close a read view previously returned by [`open_read_view`].
    fn close_read_view(&self, view_id: u64) {
        self.unregister_snapshot(view_id);
    }

    /// Number of live MVCC read views (for lifecycle diagnostics/tests).
    fn active_read_view_count(&self) -> usize {
        0
    }

    /// Atomically read the current timestamp and pin it as an active snapshot
    /// so a concurrent GC cannot prune the versions a statement is about to
    /// read (used by optimistic single-statement UPDATE).
    fn pin_snapshot(&self) -> u64 {
        self.current_ts()
    }

    fn unpin_snapshot(&self, ts: u64) {
        let _ = ts;
    }

    fn unregister_snapshot(&self, ts: u64) {
        let _ = ts;
    }

    /// Atomically commit a transaction with first-committer-wins conflict
    /// detection. The default falls back to `apply_txn` without MVCC checks.
    fn commit_txn(&self, commits: &[TableCommit], snapshot_ts: u64) -> SqlResult<()> {
        let _ = snapshot_ts;
        self.apply_txn(commits)
    }

    /// Insert rows under explicit row ids (used by transaction commit so that
    /// the engine and the log agree on identity).
    fn insert_with_ids(&self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<u64>;

    /// Apply a whole transaction. The default implementation validates every
    /// table's final state first (so constraint violations abort before
    /// anything is written) and then applies the operations. Durable engines
    /// override this to log the batch atomically.
    fn apply_txn(&self, commits: &[TableCommit]) -> SqlResult<()> {
        // 1. validate
        for commit in commits {
            if commit.drop {
                continue;
            }
            let mut after: BTreeMap<RowId, Vec<Value>> = if commit.create {
                BTreeMap::new()
            } else {
                self.scan(&commit.schema.name)?
                    .into_iter()
                    .map(|r| (r.id, r.values))
                    .collect()
            };
            for (id, row) in &commit.insert {
                after.insert(*id, row.clone());
            }
            for (id, patch) in &commit.update {
                if let Some(row) = after.get_mut(id) {
                    for (idx, value) in patch {
                        if *idx < row.len() {
                            row[*idx] = value.clone();
                        }
                    }
                }
            }
            for id in &commit.delete {
                after.remove(id);
            }
            validate_unique_state(&commit.schema, &after)?;
        }
        // 2. apply
        for commit in commits {
            if commit.drop {
                self.drop_table(&commit.schema.name)?;
                continue;
            }
            if commit.create {
                self.create_table(commit.schema.clone())?;
            }
            if !commit.insert.is_empty() {
                self.insert_with_ids(&commit.schema.name, commit.insert.clone())?;
            }
            if !commit.update.is_empty() {
                self.update(&commit.schema.name, &commit.update)?;
            }
            if !commit.delete.is_empty() {
                self.delete(&commit.schema.name, &commit.delete)?;
            }
        }
        Ok(())
    }

    /// Point lookup on a unique/primary key. Implementations with an index
    /// override this; the default is a full scan (always correct).
    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>> {
        for row in self.scan(table)? {
            let hit = cols.iter().zip(key.iter()).all(|(c, k)| {
                row.values
                    .get(*c)
                    .map(|v| yasql_core::types::cmp_values(v, k) == Some(std::cmp::Ordering::Equal))
                    .unwrap_or(false)
            });
            if hit {
                return Ok(Some(row.id));
            }
        }
        Ok(None)
    }

    /// Range scan on a single-column unique/primary key. `None` means "not
    /// indexed": the caller falls back to a scan.
    fn lookup_range(
        &self,
        _table: &str,
        _col: usize,
        _lo: Option<(&Value, bool)>,
        _hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        Ok(None)
    }

    /// Fetch one row by id. Overridden by engines that can do it directly.
    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>> {
        Ok(self.scan(table)?.into_iter().find(|r| r.id == id))
    }

    /// Rows examined since start-up, for `SHOW STATUS` / EXPLAIN evidence.
    fn rows_scanned(&self) -> u64 {
        0
    }

    /// Persist any pending state. A no-op for volatile engines.
    fn flush(&self) -> SqlResult<()> {
        Ok(())
    }

    /// Fold the log into a snapshot (graceful shutdown). Volatile engines are
    /// already in memory, so flushing is enough.
    fn checkpoint(&self) -> SqlResult<()> {
        self.flush()
    }

    /// Cheap operational counters for `SHOW STATUS` / metrics.
    fn stats(&self) -> Vec<(String, u64)> {
        Vec::new()
    }

    fn row_count(&self, table: &str) -> u64 {
        self.scan(table).map(|r| r.len() as u64).unwrap_or(0)
    }
}

/// `ERROR 1146` with the session's database name in the message.
pub fn table_not_found(db: &str, table: &str) -> MysqlError {
    MysqlError::new(
        1146,
        "42S02",
        format!("Table '{}.{}' doesn't exist", db, table),
    )
}

/// Coerce a text value coming from the WAL / a storage backend into an integer.
pub fn value_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::Double(d) => Some(*d as i64),
        Value::Decimal(digits, scale) => Some(yasql_core::types::decimal_f64(*digits, *scale) as i64),
        Value::Str(s) => parse_i64(s),
        Value::Bytes(b) => parse_i64(&String::from_utf8_lossy(b)),
        Value::Null => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yasql_core::types::DataType;

    #[test]
    fn storage_kind_parsing() {
        assert_eq!(StorageKind::parse("memory"), Some(StorageKind::Memory));
        assert_eq!(StorageKind::parse("MEM"), Some(StorageKind::Memory));
        assert_eq!(StorageKind::parse("wal"), Some(StorageKind::Wal));
        assert_eq!(StorageKind::parse("disk"), Some(StorageKind::Wal));
        assert_eq!(StorageKind::parse("bogus"), None);
        assert_eq!(StorageKind::Memory.as_str(), "memory");
        assert_eq!(StorageKind::Wal.as_str(), "wal");
    }

    #[test]
    fn schema_helpers() {
        let mut id = Column::new("id", DataType::Int);
        id.auto_increment = true;
        let schema = TableSchema::new("t", vec![id, Column::new("Name", DataType::VarChar(8))]);
        assert_eq!(schema.find_column("name"), Some(1));
        assert_eq!(schema.find_column("missing"), None);
        assert_eq!(schema.auto_increment_column(), Some(0));
        assert!(schema.row_width() > 0);
    }
}
