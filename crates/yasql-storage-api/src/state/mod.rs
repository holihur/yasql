//! In-memory MVCC table state shared by the volatile and the WAL-backed engines.
//!
//! Every committed mutation is stamped with a monotonically increasing commit
//! timestamp (`Ts`). Rows and unique-key index entries are versioned
//! (`ts -> Option<..>`): a reader with snapshot `s` sees the newest version
//! with `ts <= s`, and a `None` version is a tombstone. Transactions read at a
//! snapshot timestamp and commit with first-committer-wins conflict detection.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{
    duplicate_error, table_not_found, unique_key, value_i64, Grant, InsertOutcome, KeyPart,
    RoutineDef, RowId, StoredRow, TableCommit, TableSchema, TriggerDef, UserDef, ViewDef,
};
use yasql_core::types::{DataType, IsolationLevel, MysqlError, SqlResult, Value};

pub type Ts = u64;

#[derive(Debug, Clone)]
pub struct MemTable {
    pub schema: TableSchema,
    /// row id -> (commit ts -> Some(values) insert/update, None tombstone)
    pub rows: BTreeMap<RowId, BTreeMap<Ts, Option<Vec<Value>>>>,
    pub next_row_id: RowId,
    pub next_auto: i64,
    /// commit timestamps of TRUNCATE operations, ascending
    pub truncates: Vec<Ts>,
    /// Unique/primary key column groups, cached from the schema so point
    /// lookups and index maintenance avoid rebuilding them per call.
    pub unique_cols: Vec<Vec<usize>>,
}

impl MemTable {
    fn visible_at(&self, id: RowId, snap: Ts) -> Option<&Vec<Value>> {
        let hist = self.rows.get(&id)?;
        let (ts, ver) = hist.range(..=snap).next_back()?;
        let values = ver.as_ref()?;
        if let Some(&trunc_ts) = self.truncates.iter().rev().find(|&&t| t <= snap) {
            if *ts <= trunc_ts {
                return None;
            }
        }
        Some(values)
    }
}

/// One versioned hash map per unique group and one versioned ordered map per
/// single-column unique group.
type KeyHist = BTreeMap<Ts, Option<RowId>>;

type SecondaryRowHist = BTreeMap<RowId, BTreeMap<Ts, bool>>;
type SecondaryMap = BTreeMap<Vec<KeyPart>, SecondaryRowHist>;

#[derive(Debug, Clone, Default)]
struct TableIndex {
    groups: Vec<HashMap<Vec<KeyPart>, KeyHist>>,
    ranges: Vec<BTreeMap<KeyPart, KeyHist>>,
    /// Ordered secondary indexes (composite constraints + explicit indexes).
    secondary: Vec<SecondaryMap>,
}

fn index_key(schema: &TableSchema, row: &[Value], cols: &[usize]) -> Vec<KeyPart> {
    crate::index_key_for_schema(schema, row, cols)
}

fn keypart_to_value(kp: &KeyPart, ty: &DataType) -> Value {
    match kp {
        KeyPart::Null => Value::Null,
        KeyPart::Int(i) => Value::Int(*i),
        KeyPart::Double(bits) => Value::Double(f64::from_bits(*bits)),
        KeyPart::Bytes(b) => Value::Bytes(b.clone()),
        KeyPart::Str(s) => match ty {
            DataType::Decimal { scale, .. } => {
                yasql_core::types::parse_decimal(&Value::Str(s.clone()), *scale)
                    .map(|d| Value::Decimal(d, *scale))
                    .unwrap_or_else(|| Value::Str(s.clone()))
            }
            _ => Value::Str(s.clone()),
        },
    }
}

fn hist_at_bool(hist: &BTreeMap<Ts, bool>, snap: Ts) -> bool {
    hist.range(..=snap).next_back().map(|(_, v)| *v).unwrap_or(false)
}

fn prune_bool_hist(hist: &mut BTreeMap<Ts, bool>, active: &BTreeSet<Ts>) {
    if hist.is_empty() {
        return;
    }
    let mut keep = BTreeSet::new();
    if let Some(&latest) = hist.keys().next_back() {
        keep.insert(latest);
    }
    for &s in active {
        if let Some((&k, _)) = hist.range(..=s).next_back() {
            keep.insert(k);
        }
    }
    hist.retain(|k, _| keep.contains(k));
    if hist.len() == 1 {
        if let Some((&k, &v)) = hist.iter().next() {
            if !v && active.iter().all(|&s| s >= k) {
                hist.clear();
            }
        }
    }
}

fn has_secondary_specs(schema: &TableSchema) -> bool {
    if !schema.indexes.is_empty() {
        return true;
    }
    if schema.uniques.iter().any(|g| g.len() > 1) {
        return true;
    }
    schema.columns.iter().filter(|c| c.primary_key).count() > 1
}

fn secondary_specs(schema: &TableSchema) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = schema
        .constraint_groups()
        .into_iter()
        .filter(|(_, cols)| cols.len() > 1)
        .map(|(_, cols)| cols)
        .collect();
    for idx in &schema.indexes {
        out.push(idx.columns.clone());
    }
    out
}

fn build_table_index(
    schema: &TableSchema,
    rows: &[(RowId, Vec<Value>)],
    ts: Ts,
) -> (Vec<Vec<usize>>, TableIndex) {
    let unique_cols: Vec<Vec<usize>> = schema
        .unique_groups()
        .into_iter()
        .map(|(_, cols)| cols)
        .collect();
    let lookup_cols: Vec<Vec<usize>> = secondary_specs(schema);
    let groups = unique_cols.len();
    let mut ti = TableIndex {
        groups: vec![HashMap::new(); groups],
        ranges: vec![BTreeMap::new(); groups],
        secondary: vec![BTreeMap::new(); lookup_cols.len()],
    };
    for (id, values) in rows {
        for (gi, cols) in unique_cols.iter().enumerate() {
            if let Some(key) = crate::unique_key_for_schema(schema, values, cols) {
                ti.groups[gi]
                    .entry(key)
                    .or_default()
                    .insert(ts, Some(*id));
            }
            if cols.len() == 1 {
                let part = crate::key_part_for_schema_col(schema, cols[0], values.get(cols[0]).unwrap_or(&Value::Null));
                if part != KeyPart::Null {
                    ti.ranges[gi]
                        .entry(part)
                        .or_default()
                        .insert(ts, Some(*id));
                }
            }
        }
        for (si, cols) in lookup_cols.iter().enumerate() {
            let key = index_key(schema, values, cols);
            ti.secondary[si]
                .entry(key)
                .or_default()
                .entry(*id)
                .or_default()
                .insert(ts, true);
        }
    }
    (unique_cols, ti)
}

type UpdateCandidates = (Vec<(RowId, Vec<Value>)>, BTreeSet<RowId>);

/// Registry of active MVCC read views.
///
/// Each registered read view has a stable id and a snapshot timestamp. The
/// active timestamp set lets GC preserve exactly the versions visible to every
/// live view (plus the latest committed version) instead of retaining all
/// versions newer than a single watermark.
#[derive(Debug, Clone, Default)]
pub struct ReadViewPool {
    next_id: u64,
    views: BTreeMap<u64, Ts>,
    by_ts: BTreeMap<Ts, Vec<u64>>,
}

impl ReadViewPool {
    pub fn open(&mut self, ts: Ts) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.views.insert(id, ts);
        self.by_ts.entry(ts).or_default().push(id);
        id
    }

    pub fn close(&mut self, id: u64) -> Option<Ts> {
        let ts = self.views.remove(&id)?;
        if let Some(ids) = self.by_ts.get_mut(&ts) {
            ids.retain(|v| *v != id);
            if ids.is_empty() {
                self.by_ts.remove(&ts);
            }
        }
        Some(ts)
    }

    /// Legacy timestamp-keyed release: removes one active view at `ts`.
    pub fn close_timestamp(&mut self, ts: Ts) -> bool {
        let Some(ids) = self.by_ts.get_mut(&ts) else {
            return false;
        };
        let Some(id) = ids.pop() else {
            return false;
        };
        self.views.remove(&id);
        if ids.is_empty() {
            self.by_ts.remove(&ts);
        }
        true
    }

    pub fn active_timestamps(&self) -> BTreeSet<Ts> {
        self.by_ts.keys().copied().collect()
    }

    pub fn min_timestamp(&self) -> Option<Ts> {
        self.by_ts.keys().next().copied()
    }

    pub fn len(&self) -> usize {
        self.views.len()
    }

    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct State {
    pub tables: BTreeMap<String, MemTable>,
    indexes: BTreeMap<String, TableIndex>,
    pub commit_ts: Ts,
    read_views: ReadViewPool,
    last_gc_ts: Ts,
    pub views: BTreeMap<String, ViewDef>,
    pub triggers: BTreeMap<String, TriggerDef>,
    /// Trigger names in creation order (for firing order).
    pub trigger_order: Vec<String>,
    pub routines: BTreeMap<String, RoutineDef>,
    pub databases: BTreeSet<String>,
    /// Database default charset/collation keyed by lowercase database name.
    pub database_charsets: BTreeMap<String, (String, String)>,
    pub users: BTreeMap<String, UserDef>,
    pub global_isolation: IsolationLevel,
    pub uncommitted: BTreeMap<u32, BTreeMap<String, UncommittedTable>>,
}

#[derive(Debug, Clone, Default)]
pub struct UncommittedTable {
    pub inserts: Vec<Vec<Value>>,
    pub updates: Vec<(RowId, Vec<(usize, Value)>)>,
    pub deletes: Vec<RowId>,
}

pub fn routine_key(name: &str, kind: &str) -> String {
    format!("{}:{}", kind.to_ascii_uppercase(), key_dir(name))
}

pub fn key_dir(name: &str) -> String {
    name.to_ascii_lowercase()
}

fn hist_at<T: Clone>(hist: &BTreeMap<Ts, Option<T>>, snap: Ts) -> Option<T> {
    hist.range(..=snap).next_back().and_then(|(_, v)| v.clone())
}

/// Keep the latest version plus the newest version visible to each active
/// read view. Versions that no active view can observe are reclaimed.
fn prune_hist<T>(hist: &mut BTreeMap<Ts, Option<T>>, active: &BTreeSet<Ts>) {
    if hist.is_empty() {
        return;
    }
    let mut keep = BTreeSet::new();
    if let Some(&latest) = hist.keys().next_back() {
        keep.insert(latest);
    }
    for &s in active {
        if let Some((&k, _)) = hist.range(..=s).next_back() {
            keep.insert(k);
        }
    }
    hist.retain(|k, _| keep.contains(k));
    if hist.len() == 1 {
        if let Some((&k, v)) = hist.iter().next() {
            if v.is_none() && active.iter().all(|&s| s >= k) {
                hist.clear();
            }
        }
    }
}

fn prune_truncates(truncs: &mut Vec<Ts>, min: Ts) {
    if let Some(pos) = truncs.iter().rposition(|&t| t <= min) {
        let keep = truncs[pos];
        truncs.retain(|&t| t >= keep);
    }
}

pub fn conflict_error() -> MysqlError {
    MysqlError::new(
        1213,
        "40001",
        "Transaction conflict: row was modified by another transaction; try restarting transaction",
    )
}

mod core;
mod read;
mod write;
mod txn;

#[cfg(test)]
mod tests;
