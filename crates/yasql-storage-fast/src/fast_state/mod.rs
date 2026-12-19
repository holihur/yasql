#![allow(dead_code)]
//! In-memory MVCC table state shared by the volatile and the WAL-backed engines.
//!
//! Every committed mutation is stamped with a monotonically increasing commit
//! timestamp (`Ts`). Rows and unique-key index entries are versioned
//! (`ts -> Option<..>`): a reader with snapshot `s` sees the newest version
//! with `ts <= s`, and a `None` version is a tombstone. Transactions read at a
//! snapshot timestamp and commit with first-committer-wins conflict detection.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use yasql_storage_api::state::ReadViewPool;
use yasql_storage_api::{
    duplicate_error, table_not_found, value_i64, Grant, InsertOutcome, KeyPart, RoutineDef,
    RowId, StoredRow, TableCommit, TableSchema, TriggerDef, UserDef, ViewDef,
};
use yasql_core::types::{DataType, IsolationLevel, MysqlError, SqlResult, Value};

pub type Ts = u64;

#[derive(Debug, Clone)]
pub(crate) struct Vers<T> {
    latest_ts: Ts,
    latest: T,
    /// Older `(ts, value)` versions in ascending timestamp order.
    old: Vec<(Ts, T)>,
}

impl<T: Clone> Vers<T> {
    fn new(ts: Ts, value: T) -> Vers<T> {
        Vers { latest_ts: ts, latest: value, old: Vec::new() }
    }
    fn set(&mut self, ts: Ts, value: T) {
        if ts >= self.latest_ts {
            let old_value = std::mem::replace(&mut self.latest, value);
            let old_ts = std::mem::replace(&mut self.latest_ts, ts);
            self.old.push((old_ts, old_value));
        } else {
            let pos = self.old.partition_point(|(t, _)| *t < ts);
            self.old.insert(pos, (ts, value));
        }
    }
    fn at_with_ts(&self, snap: Ts) -> Option<(Ts, &T)> {
        if snap >= self.latest_ts {
            Some((self.latest_ts, &self.latest))
        } else {
            let idx = self.old.partition_point(|(t, _)| *t <= snap);
            if idx == 0 {
                None
            } else {
                let (ts, ref v) = self.old[idx - 1];
                Some((ts, v))
            }
        }
    }
    fn at(&self, snap: Ts) -> Option<&T> {
        self.at_with_ts(snap).map(|(_, v)| v)
    }
    fn changed_after(&self, ts: Ts) -> bool {
        self.latest_ts > ts || self.old.iter().any(|(t, _)| *t > ts)
    }
    fn prune_views(&mut self, active: &BTreeSet<Ts>) {
        let mut keep = BTreeSet::new();
        for &s in active {
            if s < self.latest_ts {
                let idx = self.old.partition_point(|(t, _)| *t <= s);
                if idx > 0 {
                    keep.insert(self.old[idx - 1].0);
                }
            }
        }
        self.old.retain(|(t, _)| keep.contains(t));
    }
}

fn set_btree<K: Ord, T: Clone>(map: &mut BTreeMap<K, Vers<T>>, key: K, ts: Ts, val: T) {
    match map.entry(key) {
        std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().set(ts, val),
        std::collections::btree_map::Entry::Vacant(e) => {
            e.insert(Vers::new(ts, val));
        }
    }
}

fn set_hash<K: Eq + std::hash::Hash, T: Clone>(map: &mut HashMap<K, Vers<T>>, key: K, ts: Ts, val: T) {
    match map.entry(key) {
        std::collections::hash_map::Entry::Occupied(mut e) => e.get_mut().set(ts, val),
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(Vers::new(ts, val));
        }
    }
}

impl Vers<Option<Vec<Value>>> {
    fn values_mut(&mut self) -> impl Iterator<Item = &mut Vec<Value>> {
        std::iter::once(&mut self.latest)
            .chain(self.old.iter_mut().map(|(_, v)| v))
            .flatten()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MemTable {
    pub schema: TableSchema,
    /// row id -> version chain (latest + history)
    pub rows: BTreeMap<RowId, Vers<Option<Vec<Value>>>>,
    pub next_row_id: RowId,
    pub next_auto: i64,
    /// commit timestamps of TRUNCATE operations, ascending
    pub truncates: Vec<Ts>,
    /// Unique/primary key column groups, cached from the schema so point
    /// lookups and index maintenance avoid rebuilding them per call.
    pub unique_cols: Arc<Vec<Vec<usize>>>,
    /// Ordered secondary index column specs (composite unique constraints +
    /// explicit CREATE INDEX), cached to avoid rebuilding per lookup.
    pub secondary_cols: Arc<Vec<Vec<usize>>>,
    /// Cached unique-key specs (label, columns) for validation errors.
    pub unique_specs: Arc<Vec<(String, Vec<usize>)>>,
    /// Single primary-key column index when the table has exactly one PK col.
    pub pk_col: Option<usize>,
    /// True while `pk_col` values are integer equal to internal `RowId`
    /// (true for a plain AUTO_INCREMENT/sequential primary key table). This
    /// permits RowId-ordered top-K scans in place of a full sort.
    pub pk_row_aligned: bool,
}

impl MemTable {
    fn visible_at(&self, id: RowId, snap: Ts) -> Option<&Vec<Value>> {
        let hist = self.rows.get(&id)?;
        let (ts, ver) = hist.at_with_ts(snap)?;
        let values = ver.as_ref()?;
        if let Some(&trunc_ts) = self.truncates.iter().rev().find(|&&t| t <= snap) {
            if ts <= trunc_ts {
                return None;
            }
        }
        Some(values)
    }
}

/// One versioned hash map per unique group and one versioned ordered map per
/// single-column unique group.
type KeyHist = Vers<Option<RowId>>;

/// Secondary index row ordering key: primary key value first (InnoDB-style
/// PK suffix), then internal RowId. This lets `ORDER BY pk [DESC] LIMIT k`
/// scan the index in the required order without sorting.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PkSortKey {
    pk: KeyPart,
    row: RowId,
}

/// Compact key tuple: single-column indexes store the KeyPart inline (no
/// per-row Vec allocation); composite keys use a Vec.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum KeyKey {
    One(KeyPart),
    Many(Vec<KeyPart>),
}

impl KeyKey {
    fn from_parts(mut parts: Vec<KeyPart>) -> KeyKey {
        if parts.len() == 1 {
            KeyKey::One(parts.pop().expect("one part"))
        } else {
            KeyKey::Many(parts)
        }
    }
    fn len(&self) -> usize {
        match self {
            KeyKey::One(_) => 1,
            KeyKey::Many(v) => v.len(),
        }
    }
    fn get(&self, i: usize) -> Option<&KeyPart> {
        match self {
            KeyKey::One(k) => {
                if i == 0 {
                    Some(k)
                } else {
                    None
                }
            }
            KeyKey::Many(v) => v.get(i),
        }
    }
    fn starts_with(&self, prefix: &KeyKey) -> bool {
        let n = prefix.len();
        if self.len() < n {
            return false;
        }
        for i in 0..n {
            if self.get(i) != prefix.get(i) {
                return false;
            }
        }
        true
    }
}

impl PartialOrd for KeyKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KeyKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let al = self.len();
        let bl = other.len();
        for i in 0..al.min(bl) {
            let ord = self.get(i).unwrap().cmp(other.get(i).unwrap());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        al.cmp(&bl)
    }
}

fn key_from_parts(parts: Vec<KeyPart>) -> KeyKey {
    if parts.len() == 1 {
        KeyKey::One(parts.into_iter().next().unwrap_or(KeyPart::Null))
    } else {
        KeyKey::Many(parts)
    }
}

fn key_key_values_schema(schema: &TableSchema, values: &[Value], cols: &[usize]) -> Option<KeyKey> {
    if cols.is_empty() {
        return Some(KeyKey::Many(Vec::new()));
    }
    if cols.len() == 1 {
        let kp = yasql_storage_api::key_part_for_schema_col(schema, cols[0], values.first().unwrap_or(&Value::Null));
        if kp == KeyPart::Null { return None; }
        return Some(KeyKey::One(kp));
    }
    let mut v = Vec::with_capacity(cols.len());
    for (i, &col) in cols.iter().enumerate() {
        let val = values.get(i).unwrap_or(&Value::Null);
        let kp = yasql_storage_api::key_part_for_schema_col(schema, col, val);
        if kp == KeyPart::Null { return None; }
        v.push(kp);
    }
    Some(KeyKey::Many(v))
}

fn unique_key_key_schema(schema: &TableSchema, row: &[Value], cols: &[usize]) -> Option<KeyKey> {
    if cols.is_empty() {
        return Some(KeyKey::Many(Vec::new()));
    }
    // Fast path: no prefix-index applies to this column set, so build the key
    // directly without the temporary Vec<Option<u32>> / Vec<KeyPart> the
    // generic schema helper allocates.
    if !schema
        .indexes
        .iter()
        .any(|ix| ix.columns == cols && ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
    {
        if cols.len() == 1 {
            let kp = yasql_storage_api::key_part_for_schema_col(
                schema,
                cols[0],
                row.get(cols[0]).unwrap_or(&Value::Null),
            );
            if kp == KeyPart::Null {
                return None;
            }
            return Some(KeyKey::One(kp));
        }
        let mut parts = Vec::with_capacity(cols.len());
        for &c in cols {
            let kp = yasql_storage_api::key_part_for_schema_col(
                schema,
                c,
                row.get(c).unwrap_or(&Value::Null),
            );
            if kp == KeyPart::Null {
                return None;
            }
            parts.push(kp);
        }
        return Some(KeyKey::Many(parts));
    }
    let parts = yasql_storage_api::unique_key_for_schema(schema, row, cols)?;
    Some(key_from_parts(parts))
}

fn index_key_schema(schema: &TableSchema, row: &[Value], cols: &[usize]) -> KeyKey {
    if !schema
        .indexes
        .iter()
        .any(|ix| ix.columns == cols && ix.prefixes.iter().any(|p| p.is_some()))
    {
        if cols.len() == 1 {
            return KeyKey::One(yasql_storage_api::key_part_for_schema_col(
                schema,
                cols[0],
                row.get(cols[0]).unwrap_or(&Value::Null),
            ));
        }
        let mut parts = Vec::with_capacity(cols.len());
        for &c in cols {
            parts.push(yasql_storage_api::key_part_for_schema_col(
                schema,
                c,
                row.get(c).unwrap_or(&Value::Null),
            ));
        }
        return key_from_parts(parts);
    }
    key_from_parts(yasql_storage_api::index_key_for_schema(schema, row, cols))
}

type SecondaryRowHist = BTreeMap<PkSortKey, Vers<bool>>;
type SecondaryMap = BTreeMap<KeyKey, SecondaryRowHist>;

fn pk_sort_key(pk_col: Option<usize>, row_id: RowId, row: &[Value]) -> PkSortKey {
    let pk = pk_col
        .map(|i| yasql_storage_api::key_part(row.get(i).unwrap_or(&Value::Null)))
        .unwrap_or(KeyPart::Int(row_id as i64));
    PkSortKey { pk, row: row_id }
}

#[derive(Debug, Clone, Default)]
struct TableIndex {
    groups: Vec<HashMap<KeyKey, KeyHist>>,
    ranges: Vec<BTreeMap<KeyPart, KeyHist>>,
    /// Ordered secondary indexes (composite constraints + explicit indexes).
    secondary: Vec<SecondaryMap>,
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

fn hist_at_bool(hist: &Vers<bool>, snap: Ts) -> bool {
    hist.at(snap).copied().unwrap_or(false)
}

fn prune_bool_hist(hist: &mut Vers<bool>, active: &BTreeSet<Ts>) -> bool {
    hist.prune_views(active);
    if !hist.latest && hist.old.is_empty() && active.iter().all(|&s| s >= hist.latest_ts) {
        return true;
    }
    false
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

fn single_pk_col(schema: &TableSchema) -> Option<usize> {
    let mut found = None;
    let mut count = 0usize;
    for (i, c) in schema.columns.iter().enumerate() {
        if c.primary_key {
            found = Some(i);
            count += 1;
        }
    }
    if count == 1 { found } else { None }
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
    let pk_col = single_pk_col(schema);
    for (id, values) in rows {
        for (gi, cols) in unique_cols.iter().enumerate() {
            if let Some(key) = unique_key_key_schema(schema, values, cols) {
                ti.groups[gi]
                    .entry(key)
                    .and_modify(|h| h.set(ts, Some(*id)))
                    .or_insert_with(|| Vers::new(ts, Some(*id)));
            }
            if cols.len() == 1 {
                let part = yasql_storage_api::key_part_for_schema_col(schema, cols[0], values.get(cols[0]).unwrap_or(&Value::Null));
                if part != KeyPart::Null {
                    ti.ranges[gi]
                        .entry(part)
                        .and_modify(|h| h.set(ts, Some(*id)))
                        .or_insert_with(|| Vers::new(ts, Some(*id)));
                }
            }
        }
        for (si, cols) in lookup_cols.iter().enumerate() {
            let key = index_key_schema(schema, values, cols);
            let sk = pk_sort_key(pk_col, *id, values);
            let rh = ti.secondary[si].entry(key).or_default();
            set_btree(rh, sk, ts, true);
        }
    }
    (unique_cols, ti)
}

type UpdateCandidates = (Vec<(RowId, Vec<Value>)>, BTreeSet<RowId>);

#[derive(Debug, Clone, Default)]
pub(crate) struct FastState {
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

pub(crate) fn routine_key(name: &str, kind: &str) -> String {
    format!("{}:{}", kind.to_ascii_uppercase(), key_dir(name))
}

pub(crate) fn key_dir(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Borrow the already-lowercase table key when possible to avoid a per-call
/// String allocation on hot paths.
pub(crate) fn table_key(name: &str) -> Cow<'_, str> {
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(name)
    }
}

fn hist_at<T: Clone>(hist: &Vers<Option<T>>, snap: Ts) -> Option<T> {
    hist.at(snap).cloned().flatten()
}

/// Keep the latest version plus the newest version visible to each active
/// read view. Returns true when the whole entry is dead and can be removed.
fn prune_hist<T: Clone>(hist: &mut Vers<Option<T>>, active: &BTreeSet<Ts>) -> bool {
    hist.prune_views(active);
    if hist.latest.is_none()
        && hist.old.is_empty()
        && active.iter().all(|&s| s >= hist.latest_ts)
    {
        return true;
    }
    false
}

fn prune_truncates(truncs: &mut Vec<Ts>, min: Ts) {
    if let Some(pos) = truncs.iter().rposition(|&t| t <= min) {
        let keep = truncs[pos];
        truncs.retain(|&t| t >= keep);
    }
}

pub(crate) fn conflict_error() -> MysqlError {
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
