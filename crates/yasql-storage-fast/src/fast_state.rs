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
    fn prune(&mut self, min: Ts) {
        if self.latest_ts <= min {
            self.old.clear();
        } else {
            let idx = self.old.partition_point(|(t, _)| *t <= min);
            if idx > 1 {
                self.old.drain(0..idx - 1);
            }
        }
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

fn key_key_values(values: &[Value]) -> Option<KeyKey> {
    if values.is_empty() {
        return Some(KeyKey::Many(Vec::new()));
    }
    if values.len() == 1 {
        let kp = yasql_storage_api::key_part(&values[0]);
        if kp == KeyPart::Null {
            return None;
        }
        return Some(KeyKey::One(kp));
    }
    let mut v = Vec::with_capacity(values.len());
    for val in values {
        let kp = yasql_storage_api::key_part(val);
        if kp == KeyPart::Null {
            return None;
        }
        v.push(kp);
    }
    Some(KeyKey::Many(v))
}

fn unique_key_key(row: &[Value], cols: &[usize]) -> Option<KeyKey> {
    if cols.is_empty() {
        return Some(KeyKey::Many(Vec::new()));
    }
    if cols.len() == 1 {
        let kp = yasql_storage_api::key_part(row.get(cols[0]).unwrap_or(&Value::Null));
        if kp == KeyPart::Null {
            return None;
        }
        return Some(KeyKey::One(kp));
    }
    let mut v = Vec::with_capacity(cols.len());
    for c in cols {
        let kp = yasql_storage_api::key_part(row.get(*c).unwrap_or(&Value::Null));
        if kp == KeyPart::Null {
            return None;
        }
        v.push(kp);
    }
    Some(KeyKey::Many(v))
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

fn index_key(row: &[Value], cols: &[usize]) -> KeyKey {
    if cols.len() == 1 {
        KeyKey::One(yasql_storage_api::key_part(
            row.get(cols[0]).unwrap_or(&Value::Null),
        ))
    } else {
        KeyKey::Many(
            cols.iter()
                .map(|c| yasql_storage_api::key_part(row.get(*c).unwrap_or(&Value::Null)))
                .collect(),
        )
    }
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

fn prune_bool_hist(hist: &mut Vers<bool>, min: Ts) -> bool {
    hist.prune(min);
    if hist.latest_ts <= min && !hist.latest {
        hist.old.clear();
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
            if let Some(key) = unique_key_key(values, cols) {
                ti.groups[gi]
                    .entry(key)
                    .and_modify(|h| h.set(ts, Some(*id)))
                    .or_insert_with(|| Vers::new(ts, Some(*id)));
            }
            if cols.len() == 1 {
                let part = yasql_storage_api::key_part(values.get(cols[0]).unwrap_or(&Value::Null));
                if part != KeyPart::Null {
                    ti.ranges[gi]
                        .entry(part)
                        .and_modify(|h| h.set(ts, Some(*id)))
                        .or_insert_with(|| Vers::new(ts, Some(*id)));
                }
            }
        }
        for (si, cols) in lookup_cols.iter().enumerate() {
            let key = index_key(values, cols);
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
    active_snapshots: BTreeMap<Ts, usize>,
    last_gc_ts: Ts,
    pub views: BTreeMap<String, ViewDef>,
    pub triggers: BTreeMap<String, TriggerDef>,
    /// Trigger names in creation order (for firing order).
    pub trigger_order: Vec<String>,
    pub routines: BTreeMap<String, RoutineDef>,
    pub databases: BTreeSet<String>,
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

/// Keep every entry newer than `min` plus the newest entry at/before `min`.
/// Returns true when the whole entry is dead and can be removed.
fn prune_hist<T: Clone>(hist: &mut Vers<Option<T>>, min: Ts) -> bool {
    hist.prune(min);
    if hist.latest_ts <= min && hist.latest.is_none() {
        hist.old.clear();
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

impl FastState {
    pub fn new() -> FastState {
        let mut st = FastState::default();
        st.databases.insert("yasql".to_string());
        st.users.insert(
            "root".to_string(),
            UserDef {
                name: "root".to_string(),
                host: "localhost".to_string(),
                password: String::new(),
                grants: vec![Grant {
                    db: None,
                    table: None,
                    privileges: vec!["ALL".to_string()],
                    grant_option: true,
                }],
            },
        );
        st
    }

    pub(crate) fn new_empty() -> FastState {
        FastState::default()
    }

    pub fn global_isolation(&self) -> IsolationLevel {
        self.global_isolation
    }

    pub fn set_global_isolation(&mut self, level: IsolationLevel) {
        self.global_isolation = level;
    }

    pub fn set_uncommitted(&mut self, conn_id: u32, commits: &[TableCommit]) {
        let mut map: BTreeMap<String, UncommittedTable> = BTreeMap::new();
        for c in commits {
            if c.create || c.drop {
                continue;
            }
            if c.insert.is_empty() && c.update.is_empty() && c.delete.is_empty() {
                continue;
            }
            let entry = map.entry(key_dir(&c.schema.name)).or_default();
            for (_id, vals) in &c.insert {
                entry.inserts.push(vals.clone());
            }
            for (id, patch) in &c.update {
                entry.updates.push((*id, patch.clone()));
            }
            for id in &c.delete {
                entry.deletes.push(*id);
            }
        }
        if map.is_empty() {
            self.uncommitted.remove(&conn_id);
        } else {
            self.uncommitted.insert(conn_id, map);
        }
    }

    pub fn clear_uncommitted(&mut self, conn_id: u32) {
        self.uncommitted.remove(&conn_id);
    }

    pub fn apply_uncommitted_overlay(
        &self,
        table: &str,
        viewer: u32,
        rows: &mut Vec<StoredRow>,
    ) {
        if self.uncommitted.is_empty() {
            return;
        }
        let key = key_dir(table);
        for (conn, tables) in &self.uncommitted {
            if *conn == viewer {
                continue;
            }
            let Some(ov) = tables.get(&key) else {
                continue;
            };
            if !ov.deletes.is_empty() {
                rows.retain(|r| !ov.deletes.contains(&r.id));
            }
            for (rid, patch) in &ov.updates {
                if let Some(row) = rows.iter_mut().find(|r| r.id == *rid) {
                    for (idx, val) in patch {
                        if *idx < row.values.len() {
                            row.values[*idx] = val.clone();
                        }
                    }
                }
            }
            for (j, vals) in ov.inserts.iter().enumerate() {
                let rid = (0x8000u64 << 48) | ((*conn as u64) << 32) | (j as u64);
                rows.push(StoredRow::new(rid, vals.clone()));
            }
        }
    }

    pub fn list_databases(&self) -> Vec<String> {
        self.databases.iter().cloned().collect()
    }

    pub fn database_exists(&self, name: &str) -> bool {
        self.databases.contains(&key_dir(name))
    }

    pub fn create_database(&mut self, name: &str, if_not_exists: bool) -> SqlResult<()> {
        let n = key_dir(name);
        if self.databases.contains(&n) {
            if if_not_exists {
                return Ok(());
            }
            return Err(MysqlError::new(
                1007,
                "HY000",
                format!("Can't create database '{}'; database exists", name),
            ));
        }
        self.databases.insert(n);
        Ok(())
    }

    pub fn drop_database(&mut self, name: &str, if_exists: bool) -> SqlResult<()> {
        let n = key_dir(name);
        if !self.databases.remove(&n) {
            if if_exists {
                return Ok(());
            }
            return Err(MysqlError::new(
                1008,
                "HY000",
                format!("Can't drop database '{}'; database doesn't exist", name),
            ));
        }
        let prefix = format!("{}.", n);
        let tables: Vec<String> = self
            .tables
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in &tables {
            self.tables.remove(k);
            self.indexes.remove(k);
        }
        let removed_triggers: Vec<String> = self
            .triggers
            .iter()
            .filter(|(k, t)| k.starts_with(&prefix) || key_dir(&t.table).starts_with(&prefix))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &removed_triggers {
            self.triggers.remove(k);
            self.trigger_order.retain(|n| n != k);
        }
        self.views.retain(|k, _| !k.starts_with(&prefix));
        self.routines.retain(|k, r| {
            let lname = key_dir(&r.name);
            !lname.starts_with(&prefix) && !k.contains(&prefix)
        });
        self.triggers
            .retain(|k, t| !k.starts_with(&prefix) && !key_dir(&t.table).starts_with(&prefix));
        Ok(())
    }

    pub fn create_user(&mut self, user: UserDef) -> SqlResult<()> {
        let k = key_dir(&user.name);
        if self.users.contains_key(&k) {
            return Err(MysqlError::new(
                1396,
                "HY000",
                format!(
                    "Operation CREATE USER failed for '{}'@'{}'",
                    user.name, user.host
                ),
            ));
        }
        self.users.insert(k, user);
        Ok(())
    }

    pub fn drop_user(&mut self, name: &str) -> SqlResult<()> {
        let k = key_dir(name);
        if self.users.remove(&k).is_some() {
            Ok(())
        } else {
            Err(MysqlError::new(
                1396,
                "HY000",
                format!("Operation DROP USER failed for '{}'", name),
            ))
        }
    }

    pub fn get_user(&self, name: &str) -> Option<UserDef> {
        self.users.get(&key_dir(name)).cloned()
    }

    pub fn list_users(&self) -> Vec<UserDef> {
        self.users.values().cloned().collect()
    }

    pub fn replace_user(&mut self, user: UserDef) -> SqlResult<()> {
        self.users.insert(key_dir(&user.name), user);
        Ok(())
    }

    pub fn current_ts(&self) -> Ts {
        self.commit_ts
    }

    fn next_ts(&mut self) -> Ts {
        self.commit_ts += 1;
        self.commit_ts
    }

    pub fn list_tables(&self) -> Vec<TableSchema> {
        self.tables.values().map(|t| t.schema.clone()).collect()
    }

    pub fn schema(&self, table: &str) -> Option<TableSchema> {
        self.tables.get(&key_dir(table)).map(|t| t.schema.clone())
    }

    pub fn has_table(&self, table: &str) -> bool {
        self.tables.contains_key(&key_dir(table))
    }

    fn table(&self, table: &str) -> SqlResult<&MemTable> {
        self.tables
            .get(&key_dir(table))
            .ok_or_else(|| table_not_found("yasql", table))
    }

    pub fn alter_table_schema(&mut self, schema: TableSchema) -> SqlResult<()> {
        let k = key_dir(&schema.name);
        let (index_changed, columns_changed, rows, ts, new_unique_cols) = {
            let t = self
                .tables
                .get(&k)
                .ok_or_else(|| table_not_found("yasql", &schema.name))?;
            let columns_changed = t.schema.columns.len() != schema.columns.len()
                || t.schema
                    .columns
                    .iter()
                    .zip(schema.columns.iter())
                    .any(|(a, b)| a.name != b.name || a.ty != b.ty);
            let index_changed = t.schema.indexes != schema.indexes
                || t.schema.uniques != schema.uniques
                || columns_changed;
            let ts = self.commit_ts;
            let rows: Vec<(RowId, Vec<Value>)> = if index_changed {
                t.rows
                    .iter()
                    .filter_map(|(id, hist)| hist_at(hist, ts).map(|v| (*id, v)))
                    .collect()
            } else {
                Vec::new()
            };
            let new_unique_cols = schema
                .unique_groups()
                .into_iter()
                .map(|(_, cols)| cols)
                .collect::<Vec<_>>();
            (index_changed, columns_changed, rows, ts, new_unique_cols)
        };
        if index_changed {
            let (u, ti) = build_table_index(&schema, &rows, ts);
            self.indexes.insert(k.clone(), ti);
            let t = self.tables.get_mut(&k).unwrap();
            if columns_changed {
                let old_names: Vec<String> =
                    t.schema.columns.iter().map(|c| c.name.to_string()).collect();
                let new_cols = schema.columns.clone();
                for hist in t.rows.values_mut() {
                    for vals in hist.values_mut() {
                        let mapped: Vec<(String, Value)> = old_names
                            .iter()
                            .cloned()
                            .zip(vals.iter().cloned())
                            .collect();
                        let next: Vec<Value> = new_cols
                            .iter()
                            .map(|c| {
                                mapped
                                    .iter()
                                    .find(|(n, _)| n.eq_ignore_ascii_case(&c.name))
                                    .map(|(_, v)| v.clone())
                                    .or_else(|| c.default.clone())
                                    .unwrap_or(Value::Null)
                            })
                            .collect();
                        *vals = next;
                    }
                }
            }
            t.unique_cols = Arc::new(u);
            t.secondary_cols = Arc::new(secondary_specs(&schema));
            t.unique_specs = Arc::new(schema.unique_groups());
            t.pk_col = single_pk_col(&schema);
            t.pk_row_aligned = false;
            t.schema = schema;
        } else {
            let t = self.tables.get_mut(&k).unwrap();
            t.unique_cols = Arc::new(new_unique_cols);
            t.secondary_cols = Arc::new(secondary_specs(&schema));
            t.unique_specs = Arc::new(schema.unique_groups());
            t.pk_col = single_pk_col(&schema);
            t.pk_row_aligned = false;
            t.schema = schema;
        }
        Ok(())
    }

    /// True when this table has foreign keys or is referenced by another
    /// table's foreign key (qualified table name expected).
    pub fn has_fk_involvement(&self, table: &str) -> bool {
        let target = key_dir(table);
        if let Some(t) = self.tables.get(&target) {
            if !t.schema.foreign_keys.is_empty() {
                return true;
            }
        }
        self.tables.values().any(|t| {
            t.schema
                .foreign_keys
                .iter()
                .any(|fk| key_dir(&fk.ref_table) == target)
        })
    }

    pub fn needs_implicit_txn(&self, table: &str) -> bool {
        !self.triggers_for_table(table).is_empty() || self.has_fk_involvement(table)
    }

    pub fn create_table(&mut self, schema: TableSchema) -> SqlResult<()> {
        let k = key_dir(&schema.name);
        if self.tables.contains_key(&k) {
            return Err(MysqlError::new(
                1050,
                "42S01",
                format!("Table '{}' already exists", schema.name),
            ));
        }
        let (unique_cols, ti) = build_table_index(&schema, &[], 0);
        let secondary_cols = secondary_specs(&schema);
        let unique_specs = schema.unique_groups();
        let pk_col = single_pk_col(&schema);
        self.tables.insert(
            k.clone(),
            MemTable {
                schema,
                rows: BTreeMap::new(),
                next_row_id: 1,
                next_auto: 1,
                truncates: Vec::new(),
                unique_cols: Arc::new(unique_cols),
                secondary_cols: Arc::new(secondary_cols),
                unique_specs: Arc::new(unique_specs),
                pk_col,
                pk_row_aligned: true,
            },
        );
        self.indexes.insert(k, ti);
        Ok(())
    }

    pub fn drop_table(&mut self, table: &str) -> SqlResult<()> {
        self.indexes.remove(&key_dir(table));
        let tk = key_dir(table);
        let removed: Vec<String> = self
            .triggers
            .iter()
            .filter(|(_, t)| key_dir(&t.table) == tk)
            .map(|(k, _)| k.clone())
            .collect();
        for k in removed {
            self.triggers.remove(&k);
            self.trigger_order.retain(|n| n != &k);
        }
        match self.tables.remove(&key_dir(table)) {
            Some(_) => Ok(()),
            None => Err(MysqlError::new(
                1051,
                "42S02",
                format!("Unknown table '{}'", table),
            )),
        }
    }

    // -- views --------------------------------------------------------------
    pub fn create_view(&mut self, def: ViewDef) -> SqlResult<()> {
        let k = key_dir(&def.name);
        if self.tables.contains_key(&k) || self.views.contains_key(&k) {
            return Err(MysqlError::new(
                1050,
                "42S01",
                format!("Table '{}' already exists", def.name),
            ));
        }
        self.views.insert(k, def);
        Ok(())
    }

    pub fn replace_view(&mut self, def: ViewDef) -> SqlResult<()> {
        let k = key_dir(&def.name);
        if self.tables.contains_key(&k) {
            return Err(MysqlError::new(
                1050,
                "42S01",
                format!("Table '{}' already exists", def.name),
            ));
        }
        self.views.insert(k, def);
        Ok(())
    }

    pub fn drop_view(&mut self, name: &str) -> SqlResult<()> {
        match self.views.remove(&key_dir(name)) {
            Some(_) => Ok(()),
            None => Err(MysqlError::new(
                1051,
                "42S02",
                format!("Unknown table '{}'", name),
            )),
        }
    }

    pub fn get_view(&self, name: &str) -> Option<ViewDef> {
        self.views.get(&key_dir(name)).cloned()
    }

    pub fn list_views(&self) -> Vec<ViewDef> {
        self.views.values().cloned().collect()
    }

    // -- triggers -----------------------------------------------------------
    pub fn create_trigger(&mut self, def: TriggerDef) -> SqlResult<()> {
        let k = key_dir(&def.name);
        if self.triggers.contains_key(&k) {
            return Err(MysqlError::new(1359, "HY000", "Trigger already exists"));
        }
        if !self.tables.contains_key(&key_dir(&def.table)) {
            return Err(table_not_found("yasql", &def.table));
        }
        self.triggers.insert(k.clone(), def);
        self.trigger_order.push(k);
        Ok(())
    }

    pub fn drop_trigger(&mut self, name: &str) -> SqlResult<()> {
        let k = key_dir(name);
        if self.triggers.remove(&k).is_some() {
            self.trigger_order.retain(|n| n != &k);
            Ok(())
        } else {
            Err(MysqlError::new(1360, "HY000", "Trigger does not exist"))
        }
    }

    pub fn list_triggers(&self) -> Vec<TriggerDef> {
        let mut out = Vec::new();
        for k in &self.trigger_order {
            if let Some(t) = self.triggers.get(k) {
                out.push(t.clone());
            }
        }
        // any entries not in order (e.g. from old snapshot) sorted
        for (k, t) in &self.triggers {
            if !self.trigger_order.contains(k) {
                out.push(t.clone());
            }
        }
        out
    }

    pub fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef> {
        if self.triggers.is_empty() {
            return Vec::new();
        }
        let target = key_dir(table);
        let mut out = Vec::new();
        for k in &self.trigger_order {
            if let Some(t) = self.triggers.get(k) {
                if key_dir(&t.table) == target {
                    out.push(t.clone());
                }
            }
        }
        for (k, t) in &self.triggers {
            if !self.trigger_order.contains(k) && key_dir(&t.table) == target {
                out.push(t.clone());
            }
        }
        out
    }

    pub fn has_triggers_for_table(&self, table: &str) -> bool {
        if self.triggers.is_empty() {
            return false;
        }
        let target = key_dir(table);
        self.triggers.values().any(|t| key_dir(&t.table) == target)
    }

    // -- routines -----------------------------------------------------------
    pub fn create_routine(&mut self, def: RoutineDef) -> SqlResult<()> {
        let k = routine_key(&def.name, &def.kind);
        if self.routines.contains_key(&k) {
            return Err(MysqlError::new(
                1304,
                "42000",
                format!("{} {} already exists", def.kind, def.name),
            ));
        }
        self.routines.insert(k, def);
        Ok(())
    }

    pub fn drop_routine(&mut self, name: &str, kind: &str) -> SqlResult<()> {
        match self.routines.remove(&routine_key(name, kind)) {
            Some(_) => Ok(()),
            None => Err(MysqlError::new(
                1305,
                "42000",
                format!("{} {} does not exist", kind, name),
            )),
        }
    }

    pub fn get_routine(&self, name: &str, kind: &str) -> Option<RoutineDef> {
        self.routines.get(&routine_key(name, kind)).cloned()
    }

    pub fn list_routines(&self) -> Vec<RoutineDef> {
        self.routines.values().cloned().collect()
    }

    /// Truncate marks a commit timestamp after which all earlier rows are
    /// invisible. Old snapshots keep seeing the pre-truncate rows.
    pub fn truncate(&mut self, table: &str) -> SqlResult<()> {
        let k = key_dir(table);
        if !self.tables.contains_key(&k) {
            return Err(table_not_found("yasql", table));
        }
        let ts = self.next_ts();
        {
            let t = self.tables.get_mut(&k).unwrap();
            t.truncates.push(ts);
            t.next_auto = 1;
        }
        self.gc_if_needed();
        Ok(())
    }

    pub fn scan_at(&self, table: &str, snap: Ts) -> SqlResult<Vec<StoredRow>> {
        let t = self.table(table)?;
        let mut out = Vec::new();
        for &id in t.rows.keys() {
            if let Some(values) = t.visible_at(id, snap) {
                out.push(StoredRow::new(id, values.clone()));
            }
        }
        Ok(out)
    }

    pub fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        self.scan_at(table, self.commit_ts)
    }

    /// Like `scan_at`, but only clones rows accepted by `pred`, so callers can
    /// filter a large table without copying every row out of the engine.
    /// Returns the matching rows plus the number of rows examined (used for
    /// the `rows_scanned` status counter).
    pub fn scan_filtered_at(
        &self,
        table: &str,
        snap: Ts,
        pred: &mut dyn FnMut(&[Value]) -> bool,
    ) -> SqlResult<(Vec<StoredRow>, u64)> {
        let t = self.table(table)?;
        let mut out = Vec::new();
        let mut examined = 0u64;
        if snap >= self.commit_ts {
            // Fast path: only the newest version of each row can be visible.
            let last_trunc = t.truncates.last().copied();
            for (&id, hist) in &t.rows {
                let ts = hist.latest_ts;
                let Some(values) = hist.latest.as_ref() else {
                    continue;
                };
                if let Some(trunc_ts) = last_trunc {
                    if ts <= trunc_ts {
                        continue;
                    }
                }
                examined += 1;
                if pred(values) {
                    out.push(StoredRow::new(id, values.clone()));
                }
            }
        } else {
            for &id in t.rows.keys() {
                if let Some(values) = t.visible_at(id, snap) {
                    examined += 1;
                    if pred(values) {
                        out.push(StoredRow::new(id, values.clone()));
                    }
                }
            }
        }
        Ok((out, examined))
    }

    pub fn row_by_id_at(&self, table: &str, id: RowId, snap: Ts) -> Option<StoredRow> {
        let t = self.tables.get(&key_dir(table))?;
        t.visible_at(id, snap).map(|values| StoredRow::new(id, values.clone()))
    }

    pub fn row_by_id(&self, table: &str, id: RowId) -> Option<StoredRow> {
        self.row_by_id_at(table, id, self.commit_ts)
    }

    /// Index-backed point lookup on a unique/primary key at snapshot `snap`.
    pub fn lookup_unique_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snap: Ts,
    ) -> Option<RowId> {
        let k = key_dir(table);
        let index = self.indexes.get(&k)?;
        let t = self.tables.get(&k)?;
        for (gi, group) in t.unique_cols.iter().enumerate() {
            if group.as_slice() != cols {
                continue;
            }
            let key = key_key_values(values)?;
            let hist = index.groups.get(gi)?.get(&key)?;
            let id = hist_at(hist, snap)?;
            return if t.visible_at(id, snap).is_some() {
                Some(id)
            } else {
                None
            };
        }
        None
    }

    pub fn lookup_unique(&self, table: &str, cols: &[usize], values: &[Value]) -> Option<RowId> {
        self.lookup_unique_at(table, cols, values, self.commit_ts)
    }

    /// Range scan over a single-column unique/primary key at snapshot `snap`.
    pub fn lookup_range_at(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snap: Ts,
    ) -> Option<Vec<RowId>> {
        let k = key_dir(table);
        let index = self.indexes.get(&k)?;
        let t = self.tables.get(&k)?;
        for (gi, group) in t.unique_cols.iter().enumerate() {
            if group.as_slice() != [col] {
                continue;
            }
            let map = index.ranges.get(gi)?;
            let lo_key = lo.map(|(v, _)| yasql_storage_api::key_part(v));
            let hi_key = hi.map(|(v, _)| yasql_storage_api::key_part(v));
            let lo_inc = lo.map(|(_, i)| i).unwrap_or(true);
            let hi_inc = hi.map(|(_, i)| i).unwrap_or(true);
            let start = match &lo_key {
                Some(k) if lo_inc => std::ops::Bound::Included(k.clone()),
                Some(k) => std::ops::Bound::Excluded(k.clone()),
                None => std::ops::Bound::Unbounded,
            };
            let end = match &hi_key {
                Some(k) if hi_inc => std::ops::Bound::Included(k.clone()),
                Some(k) => std::ops::Bound::Excluded(k.clone()),
                None => std::ops::Bound::Unbounded,
            };
            let mut out = Vec::new();
            for (_key, hist) in map.range((start, end)) {
                if let Some(id) = hist_at(hist, snap) {
                    if t.visible_at(id, snap).is_some() {
                        out.push(id);
                    }
                }
            }
            return Some(out);
        }
        None
    }

    pub fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> Option<Vec<RowId>> {
        self.lookup_range_at(table, col, lo, hi, self.commit_ts)
    }

    /// Secondary-index equality lookup over a leading prefix of `index_cols`.
    pub fn lookup_index_eq_at(
        &self,
        table: &str,
        index_cols: &[usize],
        values: &[Value],
        snap: Ts,
    ) -> Option<Vec<RowId>> {
        if values.is_empty() || values.iter().any(|v| v.is_null()) {
            return Some(Vec::new());
        }
        let k = key_dir(table);
        let t = self.tables.get(&k)?;
        let index = self.indexes.get(&k)?;
        let specs = &t.secondary_cols;
        let pos = specs
            .iter()
            .position(|cols| cols.as_slice() == index_cols)?;
        let map = index.secondary.get(pos)?;
        let prefix: KeyKey =
            key_key_values(values).unwrap_or_else(|| KeyKey::Many(Vec::new()));
        let mut out = Vec::new();
        for (key, rowhist) in map.range(prefix.clone()..) {
            if !key.starts_with(&prefix) {
                break;
            }
            for (sk, hist) in rowhist {
                let rid = sk.row;
                if hist_at_bool(hist, snap) && t.visible_at(rid, snap).is_some() {
                    out.push(rid);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    /// Secondary-index range lookup over an index after an equality prefix.
    pub fn lookup_index_range_at(
        &self,
        table: &str,
        index_cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snap: Ts,
    ) -> Option<Vec<RowId>> {
        if prefix_values.len() >= index_cols.len() {
            return Some(Vec::new());
        }
        if prefix_values.iter().any(|v| v.is_null()) {
            return Some(Vec::new());
        }
        let k = key_dir(table);
        let t = self.tables.get(&k)?;
        let index = self.indexes.get(&k)?;
        let specs = &t.secondary_cols;
        let pos = specs
            .iter()
            .position(|cols| cols.as_slice() == index_cols)?;
        let map = index.secondary.get(pos)?;
        let prefix_parts: Vec<KeyPart> = prefix_values.iter().map(yasql_storage_api::key_part).collect();
        let prefix = KeyKey::from_parts(prefix_parts.clone());
        let lo_part = lo.map(|(v, inc)| (yasql_storage_api::key_part(v), inc));
        let hi_part = hi.map(|(v, inc)| (yasql_storage_api::key_part(v), inc));
        let in_range = |kp: &KeyPart| -> bool {
            if let Some((ref lv, inc)) = lo_part {
                if *kp < *lv || (!inc && *kp == *lv) {
                    return false;
                }
            }
            if let Some((ref hv, inc)) = hi_part {
                if *kp > *hv || (!inc && *kp == *hv) {
                    return false;
                }
            }
            true
        };
        let mut out = Vec::new();
        if prefix_parts.is_empty() && index_cols.len() == 1 {
            use std::ops::Bound;
            let start = match lo_part {
                Some((ref v, true)) => Bound::Included(KeyKey::One(v.clone())),
                Some((ref v, false)) => Bound::Excluded(KeyKey::One(v.clone())),
                None => Bound::Unbounded,
            };
            let end = match hi_part {
                Some((ref v, true)) => Bound::Included(KeyKey::One(v.clone())),
                Some((ref v, false)) => Bound::Excluded(KeyKey::One(v.clone())),
                None => Bound::Unbounded,
            };
            for (_key, rowhist) in map.range((start, end)) {
                for (sk, hist) in rowhist {
                    let rid = sk.row;
                    if hist_at_bool(hist, snap) && t.visible_at(rid, snap).is_some() {
                        out.push(rid);
                    }
                }
            }
        } else if prefix_parts.is_empty() {
            for (key, rowhist) in map.iter() {
                let Some(kp) = key.get(0) else {
                    continue;
                };
                if !in_range(kp) {
                    continue;
                }
                for (sk, hist) in rowhist {
                    let rid = sk.row;
                    if hist_at_bool(hist, snap) && t.visible_at(rid, snap).is_some() {
                        out.push(rid);
                    }
                }
            }
        } else {
            for (key, rowhist) in map.range(prefix.clone()..) {
                if !key.starts_with(&prefix) {
                    break;
                }
                let Some(kp) = key.get(prefix_parts.len()) else {
                    continue;
                };
                if !in_range(kp) {
                    continue;
                }
                for (sk, hist) in rowhist {
                    let rid = sk.row;
                    if hist_at_bool(hist, snap) && t.visible_at(rid, snap).is_some() {
                        out.push(rid);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    /// Ordered index entries at snapshot `snap`; see `Storage::index_entries_at`.
    #[allow(clippy::too_many_arguments)]
    pub fn index_entries_at(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snap: Ts,
        desc: bool,
    ) -> Option<Vec<(RowId, Vec<Value>)>> {
        if prefix_values.iter().any(|v| v.is_null()) {
            return Some(Vec::new());
        }
        let k = key_dir(table);
        let t = self.tables.get(&k)?;
        let index = self.indexes.get(&k)?;
        let schema = &t.schema;
        let decode = |key: &KeyKey| -> Vec<Value> {
            let mut vals = vec![Value::Null; schema.columns.len()];
            for (ci, col) in cols.iter().enumerate() {
                if let (Some(kp), Some(c)) = (key.get(ci), schema.columns.get(*col)) {
                    vals[*col] = keypart_to_value(kp, &c.ty);
                }
            }
            vals
        };
        let prefix_parts: Vec<KeyPart> = prefix_values.iter().map(yasql_storage_api::key_part).collect();
        let prefix = KeyKey::from_parts(prefix_parts.clone());
        let lo_part = lo.map(|(v, inc)| (yasql_storage_api::key_part(v), inc));
        let hi_part = hi.map(|(v, inc)| (yasql_storage_api::key_part(v), inc));
        let in_range = |kp: &KeyPart| -> bool {
            if let Some((ref lv, inc)) = lo_part {
                if *kp < *lv || (!inc && *kp == *lv) {
                    return false;
                }
            }
            if let Some((ref hv, inc)) = hi_part {
                if *kp > *hv || (!inc && *kp == *hv) {
                    return false;
                }
            }
            true
        };
        if cols.len() == 1 {
            if let Some(gi) = t.unique_cols.iter().position(|g| g.as_slice() == cols) {
                let map = index.ranges.get(gi)?;
                let mut out = Vec::new();
                let mut visit = |kp: &KeyPart, hist: &KeyHist| {
                    if !prefix_parts.is_empty() && *kp != prefix_parts[0] {
                        return;
                    }
                    if (lo_part.is_some() || hi_part.is_some()) && !in_range(kp) {
                        return;
                    }
                    if let Some(id) = hist_at(hist, snap) {
                        if t.visible_at(id, snap).is_some() {
                            out.push((id, decode(&KeyKey::One(kp.clone()))));
                        }
                    }
                };
                if desc {
                    for (kp, hist) in map.iter().rev() {
                        visit(kp, hist);
                    }
                } else {
                    for (kp, hist) in map.iter() {
                        visit(kp, hist);
                    }
                }
                return Some(out);
            }
        }
        let specs = secondary_specs(schema);
        let pos = specs.iter().position(|c| c.as_slice() == cols)?;
        let map = index.secondary.get(pos)?;
        let mut out = Vec::new();
        let mut visit = |key: &KeyKey, rowhist: &SecondaryRowHist| {
            if !prefix_parts.is_empty() && !key.starts_with(&prefix) {
                return;
            }
            if let Some(kp) = key.get(prefix_parts.len()) {
                if (lo_part.is_some() || hi_part.is_some()) && !in_range(kp) {
                    return;
                }
            } else if lo_part.is_some() || hi_part.is_some() {
                return;
            }
            for (sk, hist) in rowhist {
                let rid = sk.row;
                if hist_at_bool(hist, snap) && t.visible_at(rid, snap).is_some() {
                    out.push((rid, decode(key)));
                }
            }
        };
        if desc {
            for (key, rowhist) in map.iter().rev() {
                visit(key, rowhist);
            }
        } else {
            for (key, rowhist) in map.iter() {
                visit(key, rowhist);
            }
        }
        Some(out)
    }

    /// Fast `index equality + ORDER BY single PK LIMIT k` using the
    /// `(key -> RowId ordered)` secondary map when RowId order == PK order.
    #[allow(clippy::too_many_arguments)]
    pub fn index_eq_topk_by_col_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snap: Ts,
        order_col: usize,
        desc: bool,
        limit: usize,
    ) -> Option<Vec<StoredRow>> {
        if values.is_empty() || values.iter().any(|v| v.is_null()) {
            return Some(Vec::new());
        }
        let kc = table_key(table);
        let k = kc.as_ref();
        let t = self.tables.get(k)?;
        if t.pk_col != Some(order_col) {
            return None;
        }
        let index = self.indexes.get(k)?;
        let pos = t
            .secondary_cols
            .iter()
            .position(|c| c.as_slice() == cols)?;
        let map = index.secondary.get(pos)?;
        if limit == 0 {
            return Some(Vec::new());
        }
        let prefix: KeyKey =
            key_key_values(values).unwrap_or_else(|| KeyKey::Many(Vec::new()));
        let mut out = Vec::with_capacity(limit);
        if desc {
            for (key, rowhist) in map.range(prefix.clone()..) {
                if !key.starts_with(&prefix) {
                    break;
                }
                for (sk, hist) in rowhist.iter().rev() {
                    if hist_at_bool(hist, snap) {
                        if let Some(vals) = t.visible_at(sk.row, snap) {
                            out.push(StoredRow::new(sk.row, vals.clone()));
                            if out.len() >= limit {
                                return Some(out);
                            }
                        }
                    }
                }
            }
        } else {
            for (key, rowhist) in map.range(prefix.clone()..) {
                if !key.starts_with(&prefix) {
                    break;
                }
                for (sk, hist) in rowhist.iter() {
                    if hist_at_bool(hist, snap) {
                        if let Some(vals) = t.visible_at(sk.row, snap) {
                            out.push(StoredRow::new(sk.row, vals.clone()));
                            if out.len() >= limit {
                                return Some(out);
                            }
                        }
                    }
                }
            }
        }
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn visit_index_eq_topk_by_col_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snap: Ts,
        order_col: usize,
        desc: bool,
        limit: usize,
        visit: &mut dyn FnMut(&[Value]) -> std::io::Result<()>,
    ) -> Option<std::io::Result<()>> {
        if values.is_empty() || values.iter().any(|v| v.is_null()) {
            return Some(Ok(()));
        }
        let kc = table_key(table);
        let k = kc.as_ref();
        let t = self.tables.get(k)?;
        if t.pk_col != Some(order_col) {
            return None;
        }
        let index = self.indexes.get(k)?;
        let pos = t
            .secondary_cols
            .iter()
            .position(|c| c.as_slice() == cols)?;
        let map = index.secondary.get(pos)?;
        if limit == 0 {
            return Some(Ok(()));
        }
        let prefix: KeyKey =
            key_key_values(values).unwrap_or_else(|| KeyKey::Many(Vec::new()));
        Some((|| -> std::io::Result<()> {
            let mut count = 0usize;
            if desc {
                'desc: for (key, rowhist) in map.range(prefix.clone()..) {
                    if !key.starts_with(&prefix) {
                        break;
                    }
                    for (sk, hist) in rowhist.iter().rev() {
                        if hist_at_bool(hist, snap) {
                            if let Some(vals) = t.visible_at(sk.row, snap) {
                                visit(vals.as_slice())?;
                                count += 1;
                                if count >= limit {
                                    break 'desc;
                                }
                            }
                        }
                    }
                }
            } else {
                'asc: for (key, rowhist) in map.range(prefix.clone()..) {
                    if !key.starts_with(&prefix) {
                        break;
                    }
                    for (sk, hist) in rowhist.iter() {
                        if hist_at_bool(hist, snap) {
                            if let Some(vals) = t.visible_at(sk.row, snap) {
                                visit(vals.as_slice())?;
                                count += 1;
                                if count >= limit {
                                    break 'asc;
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        })())
    }

    pub fn visit_unique_row_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snap: Ts,
        visit: &mut dyn FnMut(&[Value]) -> std::io::Result<()>,
    ) -> Option<std::io::Result<()>> {
        let kc = table_key(table);
        let k = kc.as_ref();
        let t = self.tables.get(k)?;
        let id = match self.lookup_unique_at(table, cols, key, snap) {
            Some(id) => id,
            None => return Some(Ok(())),
        };
        if let Some(vals) = t.visible_at(id, snap) {
            return Some(visit(vals.as_slice()));
        }
        Some(Ok(()))
    }

    /// Basic table row estimate (O(1), includes MVCC tombstones).
    pub fn table_row_count(&self, table: &str) -> u64 {
        self.tables
            .get(&key_dir(table))
            .map(|t| t.rows.len() as u64)
            .unwrap_or(0)
    }

    /// Append rows with freshly assigned ids.
    pub fn insert(&mut self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        let start = self
            .next_row_id(table)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let ids: Vec<RowId> = (start..start + rows.len() as u64).collect();
        self.validate_insert_ids(table, &ids, &rows)?;
        let with_ids: Vec<(RowId, Vec<Value>)> = ids.iter().copied().zip(rows).collect();
        let ts = self.next_ts();
        self.apply_insert_at(table, with_ids, ts)?;
        Ok(InsertOutcome { row_ids: ids, auto_ids: Vec::new() })
    }

    fn apply_insert_at(
        &mut self,
        table: &str,
        rows: Vec<(RowId, Vec<Value>)>,
        ts: Ts,
    ) -> SqlResult<()> {
        let kc = table_key(table);
        let k = kc.as_ref();
        let snap = self.commit_ts;
        let (tables, indexes) = (&mut self.tables, &mut self.indexes);
        let t = tables
            .get_mut(k)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let groups = t.unique_cols.clone();
        let sec_cols = t.secondary_cols.clone();
        let auto_idx = t.schema.auto_increment_column();
        let pk_col = t.pk_col;
        let mut pk_aligned = t.pk_row_aligned;
        let mut index_opt = indexes.get_mut(k);
        for (id, values) in rows {
            let old = if id >= t.next_row_id {
                None
            } else if t.rows.contains_key(&id) {
                t.visible_at(id, snap).cloned()
            } else {
                None
            };
            if let Some(explicit) = auto_idx.and_then(|i| values.get(i)) {
                if let Some(n) = value_i64(explicit) {
                    if n >= t.next_auto {
                        t.next_auto = n.saturating_add(1);
                    }
                }
            }
            if id >= t.next_row_id {
                t.next_row_id = id + 1;
            }
            if pk_aligned {
                match pk_col.and_then(|i| values.get(i)) {
                    Some(Value::Int(n)) if *n == id as i64 => {}
                    _ => pk_aligned = false,
                }
            }
            if let Some(index) = index_opt.as_mut() {
                if old.is_none() {
                    for (gi, cols) in groups.iter().enumerate() {
                        if let Some(nk) = unique_key_key(&values, cols) {
                            if let Some(m) = index.groups.get_mut(gi) {
                                set_hash(m, nk, ts, Some(id));
                            }
                        }
                        if cols.len() == 1 {
                            let part =
                                yasql_storage_api::key_part(values.get(cols[0]).unwrap_or(&Value::Null));
                            if part != KeyPart::Null {
                                if let Some(m) = index.ranges.get_mut(gi) {
                                    set_btree(m, part, ts, Some(id));
                                }
                            }
                        }
                    }
                    let new_sk = pk_sort_key(pk_col, id, &values);
                    for (si, cols) in sec_cols.iter().enumerate() {
                        let new_key = index_key(&values, cols);
                        if let Some(m) = index.secondary.get_mut(si) {
                            let rh = m.entry(new_key).or_default();
                            set_btree(rh, new_sk.clone(), ts, true);
                        }
                    }
                    set_btree(&mut t.rows, id, ts, Some(values));
                    continue;
                }
                for (gi, cols) in groups.iter().enumerate() {
                    let old_key = old.as_ref().and_then(|r| unique_key_key(r, cols));
                    let new_key = unique_key_key(&values, cols);
                    if old_key != new_key {
                        if let (Some(ok), Some(m)) = (old_key, index.groups.get_mut(gi)) {
                            set_hash(m, ok, ts, None);
                        }
                    }
                    if let Some(nk) = new_key {
                        if let Some(m) = index.groups.get_mut(gi) {
                            set_hash(m, nk, ts, Some(id));
                        }
                    }
                    if cols.len() == 1 {
                        let old_part = old
                            .as_ref()
                            .map(|r| yasql_storage_api::key_part(r.get(cols[0]).unwrap_or(&Value::Null)));
                        let new_part =
                            yasql_storage_api::key_part(values.get(cols[0]).unwrap_or(&Value::Null));
                        if old_part != Some(new_part.clone()) {
                            if let Some(op) = old_part {
                                if op != KeyPart::Null {
                                    if let Some(m) = index.ranges.get_mut(gi) {
                                        set_btree(m, op, ts, None);
                                    }
                                }
                            }
                        }
                        if new_part != KeyPart::Null {
                            if let Some(m) = index.ranges.get_mut(gi) {
                                set_btree(m, new_part, ts, Some(id));
                            }
                        }
                    }
                }
                let new_sk = pk_sort_key(pk_col, id, &values);
                let old_sk = old.as_ref().map(|r| pk_sort_key(pk_col, id, r));
                for (si, cols) in sec_cols.iter().enumerate() {
                    let old_key = old.as_ref().map(|r| index_key(r, cols));
                    let new_key = index_key(&values, cols);
                    if let Some(m) = index.secondary.get_mut(si) {
                        if old_key.as_ref() != Some(&new_key) {
                            if let Some(ok) = old_key {
                                let rh = m.entry(ok).or_default();
                                set_btree(rh, old_sk.clone().unwrap(), ts, false);
                            }
                        }
                        let rh = m.entry(new_key).or_default();
                        set_btree(rh, new_sk.clone(), ts, true);
                    }
                }
            }
            set_btree(&mut t.rows, id, ts, Some(values));
        }
        t.pk_row_aligned = pk_aligned;
        self.gc_if_needed();
        Ok(())
    }

    /// Write rows under explicit ids (durable engines / transaction commit).
    pub fn insert_with_ids(&mut self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<()> {
        let ids: Vec<RowId> = rows.iter().map(|(id, _)| *id).collect();
        let values: Vec<Vec<Value>> = rows.iter().map(|(_, v)| v.clone()).collect();
        self.validate_insert_ids(table, &ids, &values)?;
        let ts = self.next_ts();
        self.apply_insert_at(table, rows, ts)
    }

    /// Replay path: the log was validated before it was written.
    pub fn insert_with_ids_unchecked(
        &mut self,
        table: &str,
        rows: Vec<(RowId, Vec<Value>)>,
    ) -> SqlResult<()> {
        let ts = self.next_ts();
        self.apply_insert_at(table, rows, ts)
    }

    fn validate_insert_ids(
        &self,
        table: &str,
        ids: &[RowId],
        rows: &[Vec<Value>],
    ) -> SqlResult<()> {
        let schema = self
            .schema(table)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let candidates: Vec<(RowId, &[Value])> = ids
            .iter()
            .copied()
            .zip(rows.iter().map(|r| r.as_slice()))
            .collect();
        self.check_unique(table, &schema, &candidates, &BTreeSet::new())
    }

    fn check_unique(
        &self,
        table: &str,
        schema: &TableSchema,
        candidates: &[(RowId, &[Value])],
        skip: &BTreeSet<RowId>,
    ) -> SqlResult<()> {
        let groups = schema.unique_groups();
        if groups.is_empty() {
            return Ok(());
        }
        let t = self
            .tables
            .get(&key_dir(table))
            .ok_or_else(|| table_not_found("yasql", table))?;
        let ts = self.commit_ts;

        for (label, cols) in &groups {
            let mut seen: HashMap<KeyKey, RowId> = HashMap::new();
            for &id in t.rows.keys() {
                if skip.contains(&id) {
                    continue;
                }
                if let Some(row) = t.visible_at(id, ts) {
                    if let Some(k) = unique_key_key(row, cols) {
                        seen.entry(k).or_insert(id);
                    }
                }
            }
            for (id, row) in candidates {
                if let Some(k) = unique_key_key(row, cols) {
                    if seen.contains_key(&k) {
                        return Err(duplicate_error(table, label, row, cols));
                    }
                    seen.insert(k, *id);
                }
            }
        }
        Ok(())
    }

    fn update_candidates(
        &self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
    ) -> SqlResult<UpdateCandidates> {
        let t = self.table(table)?;
        let ts = self.commit_ts;
        let mut out = Vec::with_capacity(changes.len());
        let mut skip = BTreeSet::new();
        for (id, patch) in changes {
            if let Some(row) = t.visible_at(*id, ts) {
                let mut new_row = row.clone();
                for (idx, value) in patch {
                    if *idx < new_row.len() {
                        new_row[*idx] = value.clone();
                    }
                }
                skip.insert(*id);
                out.push((*id, new_row));
            }
        }
        Ok((out, skip))
    }

    /// Apply an update only if none of the target rows changed after
    /// `snapshot_ts` (optimistic concurrency for autocommit UPDATE).
    pub fn update_checked(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        snapshot_ts: Ts,
    ) -> SqlResult<u64> {
        for (id, _) in changes {
            if self.row_changed_since(table, *id, snapshot_ts) {
                return Err(conflict_error());
            }
        }
        self.update(table, changes)
    }

    /// Apply an update whose unique/constraint validation has already been
    /// performed by the group-commit batch validator.
    /// Apply integer `+ delta` updates to the latest row selected by a unique
    /// key, without optimistic snapshot conflict (serialized by the applier).
    pub fn increment_by_key(
        &mut self,
        table: &str,
        key_cols: &[usize],
        key_values: &[Value],
        increments: &[(usize, i64)],
    ) -> SqlResult<u64> {
        let ts = self.commit_ts;
        let Some(id) = self.lookup_unique_at(table, key_cols, key_values, ts) else {
            return Ok(0);
        };
        let kc = table_key(table);
        let k = kc.as_ref();
        let old = match self
            .tables
            .get(k)
            .and_then(|t| t.visible_at(id, ts))
        {
            Some(v) => v.clone(),
            None => return Ok(0),
        };
        let mut patch: Vec<(usize, Value)> = Vec::with_capacity(increments.len());
        for (col, delta) in increments {
            let new_val = match old.get(*col) {
                Some(Value::Int(n)) => Value::Int(n.wrapping_add(*delta)),
                Some(Value::Null) => Value::Null,
                _ => return Err(MysqlError::new(1105, "HY000", "increment target is not an integer")),
            };
            patch.push((*col, new_val));
        }
        let ts2 = self.next_ts();
        self.apply_update_at(table, &[(id, patch)], ts2)
    }

    pub fn update_unchecked(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
    ) -> SqlResult<u64> {
        let ts = self.next_ts();
        self.apply_update_at(table, changes, ts)
    }

    pub fn update(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
    ) -> SqlResult<u64> {
        let schema = self
            .schema(table)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let (candidates, skip) = self.update_candidates(table, changes)?;
        if !candidates.is_empty() {
            let refs: Vec<(RowId, &[Value])> = candidates
                .iter()
                .map(|(id, row)| (*id, row.as_slice()))
                .collect();
            self.check_unique(table, &schema, &refs, &skip)?;
        }
        let ts = self.next_ts();
        self.apply_update_at(table, changes, ts)
    }

    fn apply_update_at(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        ts: Ts,
    ) -> SqlResult<u64> {
        let kc = table_key(table);
        let k = kc.as_ref();
        let groups = self
            .tables
            .get(k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .unique_cols
            .clone();
        let snap = self.commit_ts;
        let sec_cols = self
            .tables
            .get(k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .secondary_cols
            .clone();

        let mut stale: Vec<(usize, KeyKey)> = Vec::new();
        let mut stale_ranges: Vec<(usize, KeyPart)> = Vec::new();
        let mut fresh: Vec<(usize, KeyKey, RowId)> = Vec::new();
        let mut fresh_ranges: Vec<(usize, KeyPart, RowId)> = Vec::new();
        let mut sec_stale: Vec<(usize, KeyKey, PkSortKey)> = Vec::new();
        let mut sec_fresh: Vec<(usize, KeyKey, PkSortKey)> = Vec::new();
        let mut staged: Vec<(RowId, Vec<Value>)> = Vec::new();

        {
            let t = self
                .tables
                .get(k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for (id, patch) in changes {
                let Some(old_ref) = t.visible_at(*id, snap) else {
                    continue;
                };
                let old = old_ref.clone();
                let mut new_row = old.clone();
                for (idx, value) in patch {
                    if *idx < new_row.len() {
                        new_row[*idx] = value.clone();
                    }
                }
                for (gi, cols) in groups.iter().enumerate() {
                    let old_key = unique_key_key(&old, cols);
                    let new_key = unique_key_key(&new_row, cols);
                    if old_key != new_key {
                        if let Some(ok) = old_key {
                            stale.push((gi, ok));
                        }
                        if let Some(nk) = new_key {
                            fresh.push((gi, nk, *id));
                        }
                    }
                    if cols.len() == 1 {
                        let op = yasql_storage_api::key_part(old.get(cols[0]).unwrap_or(&Value::Null));
                        let np = yasql_storage_api::key_part(new_row.get(cols[0]).unwrap_or(&Value::Null));
                        if op != np {
                            if op != KeyPart::Null {
                                stale_ranges.push((gi, op));
                            }
                            if np != KeyPart::Null {
                                fresh_ranges.push((gi, np, *id));
                            }
                        }
                    }
                }
                let pk_col = t.pk_col;
                let old_sk = pk_sort_key(pk_col, *id, &old);
                let new_sk = pk_sort_key(pk_col, *id, &new_row);
                for (si, cols) in sec_cols.iter().enumerate() {
                    let old_key = index_key(&old, cols);
                    let new_key = index_key(&new_row, cols);
                    if old_key != new_key {
                        sec_stale.push((si, old_key, old_sk.clone()));
                        sec_fresh.push((si, new_key, new_sk.clone()));
                    }
                }
                staged.push((*id, new_row));
            }
        }
        let affected = staged.len() as u64;
        {
            let t = self
                .tables
                .get_mut(k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for (id, new_row) in staged {
                set_btree(&mut t.rows, id, ts, Some(new_row));
            }
        }
        if let Some(index) = self.indexes.get_mut(k) {
            for (gi, key) in &stale {
                if let Some(m) = index.groups.get_mut(*gi) {
                    set_hash(m, key.clone(), ts, None);
                }
            }
            for (gi, key) in &stale_ranges {
                if let Some(m) = index.ranges.get_mut(*gi) {
                    set_btree(m, key.clone(), ts, None);
                }
            }
            for (gi, key, id) in fresh {
                if let Some(m) = index.groups.get_mut(gi) {
                    set_hash(m, key, ts, Some(id));
                }
            }
            for (gi, key, id) in fresh_ranges {
                if let Some(m) = index.ranges.get_mut(gi) {
                    set_btree(m, key, ts, Some(id));
                }
            }
            for (si, key, sk) in sec_stale {
                if let Some(m) = index.secondary.get_mut(si) {
                    let rh = m.entry(key).or_default();
                    set_btree(rh, sk, ts, false);
                }
            }
            for (si, key, sk) in sec_fresh {
                if let Some(m) = index.secondary.get_mut(si) {
                    let rh = m.entry(key).or_default();
                    set_btree(rh, sk, ts, true);
                }
            }
        }
        self.gc_if_needed();
        Ok(affected)
    }

    pub fn delete(&mut self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        let ts = self.next_ts();
        self.apply_delete_at(table, ids, ts)
    }

    fn apply_delete_at(&mut self, table: &str, ids: &[RowId], ts: Ts) -> SqlResult<u64> {
        let kc = table_key(table);
        let k = kc.as_ref();
        let groups = self
            .tables
            .get(k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .unique_cols
            .clone();
        let snap = self.commit_ts;
        let sec_cols = self
            .tables
            .get(k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .secondary_cols
            .clone();
        let mut removed: Vec<(usize, KeyKey)> = Vec::new();
        let mut removed_ranges: Vec<(usize, KeyPart)> = Vec::new();
        let mut removed_sec: Vec<(usize, KeyKey, PkSortKey)> = Vec::new();
        let mut staged: Vec<RowId> = Vec::new();
        {
            let t = self
                .tables
                .get(k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for id in ids {
                let Some(row_ref) = t.visible_at(*id, snap) else {
                    continue;
                };
                let row = row_ref.clone();
                for (gi, cols) in groups.iter().enumerate() {
                    if let Some(key) = unique_key_key(&row, cols) {
                        removed.push((gi, key));
                    }
                    if cols.len() == 1 {
                        let part = yasql_storage_api::key_part(row.get(cols[0]).unwrap_or(&Value::Null));
                        if part != KeyPart::Null {
                            removed_ranges.push((gi, part));
                        }
                    }
                }
                let pk_col = t.pk_col;
                let sk = pk_sort_key(pk_col, *id, &row);
                for (si, cols) in sec_cols.iter().enumerate() {
                    removed_sec.push((si, index_key(&row, cols), sk.clone()));
                }
                staged.push(*id);
            }
        }
        let affected = staged.len() as u64;
        {
            let t = self
                .tables
                .get_mut(k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for id in staged {
                set_btree(&mut t.rows, id, ts, None);
            }
        }
        if let Some(index) = self.indexes.get_mut(k) {
            for (gi, key) in removed {
                if let Some(m) = index.groups.get_mut(gi) {
                    set_hash(m, key, ts, None);
                }
            }
            for (gi, key) in removed_ranges {
                if let Some(m) = index.ranges.get_mut(gi) {
                    set_btree(m, key, ts, None);
                }
            }
            for (si, key, sk) in removed_sec {
                if let Some(m) = index.secondary.get_mut(si) {
                    let rh = m.entry(key).or_default();
                    set_btree(rh, sk, ts, false);
                }
            }
        }
        self.gc_if_needed();
        Ok(affected)
    }

    pub fn allocate_auto_ids(&mut self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        let t = self
            .tables
            .get_mut(&key_dir(table))
            .ok_or_else(|| table_not_found("yasql", table))?;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(t.next_auto);
            t.next_auto += 1;
        }
        Ok(out)
    }

    /// Restore the auto-increment counter during replay.
    pub fn set_auto_after(&mut self, table: &str, first: i64, count: u64) -> SqlResult<()> {
        let t = self
            .tables
            .get_mut(&key_dir(table))
            .ok_or_else(|| table_not_found("yasql", table))?;
        let end = first.saturating_add(count as i64);
        if end > t.next_auto {
            t.next_auto = end;
        }
        Ok(())
    }

    pub fn auto_counter(&self, table: &str) -> Option<i64> {
        self.tables.get(&key_dir(table)).map(|t| t.next_auto)
    }

    pub fn next_row_id(&self, table: &str) -> Option<RowId> {
        self.tables.get(&key_dir(table)).map(|t| t.next_row_id)
    }

    /// Latest visible rows as a map (used by unique validation at commit).
    pub fn visible_rows_map(&self, table: &str) -> BTreeMap<RowId, Vec<Value>> {
        let mut out = BTreeMap::new();
        if let Some(t) = self.tables.get(&key_dir(table)) {
            let ts = self.commit_ts;
            for &id in t.rows.keys() {
                if let Some(v) = t.visible_at(id, ts) {
                    out.insert(id, v.clone());
                }
            }
        }
        out
    }

    /// True when the row has any version committed after `snapshot_ts`.
    pub fn row_changed_since(&self, table: &str, id: RowId, snapshot_ts: Ts) -> bool {
        let Some(t) = self.tables.get(&key_dir(table)) else {
            return false;
        };
        match t.rows.get(&id) {
            Some(hist) => hist.changed_after(snapshot_ts),
            None => false,
        }
    }

    pub fn row_counts(&self) -> (u64, u64, u64) {
        let mut tables = 0u64;
        let mut rows = 0u64;
        let mut bytes = 0u64;
        let ts = self.commit_ts;
        for t in self.tables.values() {
            tables += 1;
            for &id in t.rows.keys() {
                if t.visible_at(id, ts).is_some() {
                    rows += 1;
                    bytes += t.schema.row_width() as u64;
                }
            }
        }
        (tables, rows, bytes)
    }

    // -- snapshot registry / garbage collection ----------------------------

    pub fn register_snapshot(&mut self, ts: Ts) {
        *self.active_snapshots.entry(ts).or_insert(0) += 1;
    }

    pub fn unregister_snapshot(&mut self, ts: Ts) {
        if let Some(count) = self.active_snapshots.get_mut(&ts) {
            if *count <= 1 {
                self.active_snapshots.remove(&ts);
            } else {
                *count -= 1;
            }
        }
        self.gc_if_needed();
    }

    pub fn min_active_snapshot(&self) -> Ts {
        self.active_snapshots
            .keys()
            .next()
            .copied()
            .unwrap_or(self.commit_ts)
    }

    /// Prune versions that no active snapshot can see.
    pub fn gc(&mut self) {
        let min = self.min_active_snapshot();
        for t in self.tables.values_mut() {
            t.rows.retain(|_, h| !prune_hist(h, min));
            prune_truncates(&mut t.truncates, min);
        }
        for idx in self.indexes.values_mut() {
            for m in &mut idx.groups {
                m.retain(|_, h| !prune_hist(h, min));
            }
            for m in &mut idx.ranges {
                m.retain(|_, h| !prune_hist(h, min));
            }
            for m in &mut idx.secondary {
                for rh in m.values_mut() {
                    rh.retain(|_, h| !prune_bool_hist(h, min));
                }
                m.retain(|_, rh| !rh.is_empty());
            }
        }
        self.last_gc_ts = self.commit_ts;
    }

    pub fn gc_if_needed(&mut self) {
        if self.active_snapshots.is_empty()
            && self.commit_ts.saturating_sub(self.last_gc_ts) >= 2048
        {
            self.gc();
        }
    }

    // -- transaction commit planning ---------------------------------------

    /// Validate a transaction commit against the current committed state and
    /// produce the concrete operations (fresh row ids for inserts).
    pub fn plan_txn(
        &self,
        commits: &[TableCommit],
        snapshot_ts: Ts,
    ) -> SqlResult<Vec<super::fast_wal::WalRecord>> {
        use super::fast_wal::WalRecord;
        let mut ops: Vec<WalRecord> = Vec::new();
        for commit in commits {
            let name = commit.schema.name.clone();
            if commit.drop {
                if !self.has_table(&name) {
                    return Err(MysqlError::new(
                        1051,
                        "42S02",
                        format!("Unknown table '{}'", name),
                    ));
                }
                ops.push(WalRecord::DropTable(name));
                continue;
            }
            if commit.create {
                if self.has_table(&name) {
                    return Err(MysqlError::new(
                        1050,
                        "42S01",
                        format!("Table '{}' already exists", name),
                    ));
                }
                ops.push(WalRecord::CreateTable(commit.schema.clone()));
            } else if !self.has_table(&name) {
                return Err(table_not_found("yasql", &name));
            }

            if !commit.create {
                if let Some(t) = self.tables.get(&key_dir(&name)) {
                    if let Some(&last_trunc) = t.truncates.last() {
                        if last_trunc > snapshot_ts
                            && (!commit.update.is_empty() || !commit.delete.is_empty())
                        {
                            return Err(conflict_error());
                        }
                    }
                }
                for (id, _) in &commit.update {
                    if self.row_changed_since(&name, *id, snapshot_ts) {
                        return Err(conflict_error());
                    }
                }
                for id in &commit.delete {
                    if self.row_changed_since(&name, *id, snapshot_ts) {
                        return Err(conflict_error());
                    }
                }
            }

            // final-state unique validation + fresh row ids for inserts
            let mut after: BTreeMap<RowId, Vec<Value>> = if commit.create {
                BTreeMap::new()
            } else {
                self.visible_rows_map(&name)
            };
            let base_id = if commit.create {
                1
            } else {
                self.next_row_id(&name).unwrap_or(1)
            };
            let mut insert_rows: Vec<(RowId, Vec<Value>)> = Vec::new();
            for (offset, (_old, values)) in commit.insert.iter().enumerate() {
                let rid = base_id + offset as u64;
                after.insert(rid, values.clone());
                insert_rows.push((rid, values.clone()));
            }
            for (id, patch) in &commit.update {
                if let Some(row) = after.get_mut(id) {
                    for (i, v) in patch {
                        if *i < row.len() {
                            row[*i] = v.clone();
                        }
                    }
                }
            }
            for id in &commit.delete {
                after.remove(id);
            }
            yasql_storage_api::validate_unique_state(&commit.schema, &after)?;

            if !insert_rows.is_empty() {
                ops.push(WalRecord::Insert {
                    table: name.clone(),
                    rows: insert_rows,
                });
            }
            if !commit.update.is_empty() {
                ops.push(WalRecord::Update {
                    table: name.clone(),
                    changes: commit.update.clone(),
                });
            }
            if !commit.delete.is_empty() {
                ops.push(WalRecord::Delete {
                    table: name.clone(),
                    ids: commit.delete.clone(),
                });
            }
        }
        Ok(ops)
    }

    /// Apply planned transaction operations at one commit timestamp.
    pub fn apply_txn_ops(&mut self, ops: &[super::fast_wal::WalRecord]) -> SqlResult<()> {
        use super::fast_wal::WalRecord;
        let ts = self.next_ts();
        for op in ops {
            match op {
                WalRecord::CreateTable(schema) => self.create_table(schema.clone())?,
                WalRecord::DropTable(name) => self.drop_table(name)?,
                WalRecord::Truncate(name) => {
                    let k = key_dir(name);
                    let t = self
                        .tables
                        .get_mut(&k)
                        .ok_or_else(|| table_not_found("yasql", name))?;
                    t.truncates.push(ts);
                    t.next_auto = 1;
                }
                WalRecord::Insert { table, rows } => {
                    self.apply_insert_at(table, rows.clone(), ts)?
                }
                WalRecord::Update { table, changes } => {
                    self.apply_update_at(table, changes, ts)?;
                }
                WalRecord::Delete { table, ids } => {
                    self.apply_delete_at(table, ids, ts)?;
                }
                WalRecord::AllocateIds { table, first, count } => {
                    self.set_auto_after(table, *first, *count)?;
                }
                WalRecord::Increment { table, key_cols, key_values, changes } => {
                    self.increment_by_key(table, key_cols, key_values, changes)?;
                }
                WalRecord::Txn(_) => {
                    return Err(MysqlError::new(1105, "HY000", "nested transaction in WAL"));
                }
                WalRecord::CreateView { .. }
                | WalRecord::ReplaceView { .. }
                | WalRecord::DropView { .. }
                | WalRecord::CreateTrigger { .. }
                | WalRecord::DropTrigger { .. }
                | WalRecord::CreateRoutine { .. }
                | WalRecord::DropRoutine { .. }
                | WalRecord::AlterTable { .. }
                | WalRecord::CreateDatabase { .. }
                | WalRecord::DropDatabase { .. }
                | WalRecord::CreateUser(_)
                | WalRecord::DropUser { .. }
                | WalRecord::ReplaceUser(_)
                | WalRecord::SetGlobalIsolation { .. } => {
                    return Err(MysqlError::new(
                        1105,
                        "HY000",
                        "schema object changes are not allowed inside a transaction record",
                    ));
                }
            }
        }
        self.gc_if_needed();
        Ok(())
    }
}

/// Batch validation for the group-commit applier (S2).
///
/// The applier must reject a batch exactly when applying its records one by one
/// would fail, including conflicts *inside* the batch (e.g. two inserts of the
/// same unique key). This runs the same checks as the live paths, against the
/// live state overlaid with the batch's own effects.
#[derive(Default)]
struct BatchSim {
    /// key tuples removed (by delete/update) per unique-group index
    removed: HashMap<usize, std::collections::HashSet<KeyKey>>,
    /// key tuples added per unique-group index
    added: HashMap<usize, std::collections::HashSet<KeyKey>>,
    /// rows written by the batch, by row id
    rows: BTreeMap<RowId, Vec<Value>>,
    /// live rows deleted by the batch
    deleted: std::collections::HashSet<RowId>,
    /// live keys become irrelevant after TRUNCATE
    truncated: bool,
    created: bool,
    dropped: bool,
    /// schema for tables created inside the batch (live state has none)
    schema: Option<TableSchema>,
}

impl FastState {
    /// True when `key` exists at the latest committed state for exactly `cols`.
    fn key_exists(&self, table: &str, cols: &[usize], key: &KeyKey) -> bool {
        let k = key_dir(table);
        let Some(index) = self.indexes.get(&k) else {
            return false;
        };
        let Some(schema) = self.schema(table) else {
            return false;
        };
        let Some(t) = self.tables.get(&k) else {
            return false;
        };
        let ts = self.commit_ts;
        for (gi, (_, group)) in schema.unique_groups().iter().enumerate() {
            if group.as_slice() == cols {
                return index
                    .groups
                    .get(gi)
                    .and_then(|m| m.get(key))
                    .and_then(|h| hist_at(h, ts))
                    .map(|id| t.visible_at(id, ts).is_some())
                    .unwrap_or(false);
            }
        }
        false
    }

    /// Validate a batch of WAL records in order. `Ok(())` means every record
    /// would apply successfully in that order.
    pub fn validate_batch(&self, recs: &[super::fast_wal::WalRecord]) -> SqlResult<()> {
        let refs: Vec<&super::fast_wal::WalRecord> = recs.iter().collect();
        self.validate_batch_refs(&refs)
    }

    #[allow(clippy::needless_lifetimes)]
    pub fn validate_batch_refs<'r>(&self, recs: &[&'r super::fast_wal::WalRecord]) -> SqlResult<()> {
        use super::fast_wal::WalRecord;

        if !recs.is_empty() && recs.iter().all(|r| matches!(r, WalRecord::Insert { .. })) {
            struct InsertTable<'a, 'r> {
                key: &'r str,
                t: &'a MemTable,
                index: Option<&'a TableIndex>,
                seen: Vec<Vec<KeyKey>>,
                rows_cap: usize,
            }
            let mut tables: Vec<InsertTable> = Vec::with_capacity(1);
            let ts = self.commit_ts;
            for rec in recs {
                let WalRecord::Insert { table, rows } = *rec else {
                    continue;
                };
                let pos = match tables
                    .iter()
                    .position(|tb| tb.key.eq_ignore_ascii_case(table))
                {
                    Some(pos) => pos,
                    None => {
                        let k = key_dir(table);
                        let t = self
                            .tables
                            .get(&k)
                            .ok_or_else(|| table_not_found("yasql", table))?;
                        let index = self.indexes.get(&k);
                        tables.push(InsertTable {
                            key: table,
                            t,
                            index,
                            seen: Vec::new(),
                            rows_cap: rows.len(),
                        });
                        tables.len() - 1
                    }
                };
                if tables[pos].seen.is_empty() {
                    let ngroups = tables[pos].t.unique_specs.len();
                    let cap = tables[pos].rows_cap;
                    for _ in 0..ngroups {
                        tables[pos].seen.push(Vec::with_capacity(cap));
                    }
                }
                let tb = &mut tables[pos];
                for (_id, values) in rows {
                    for (gi, (label, cols)) in tb.t.unique_specs.iter().enumerate() {
                        let Some(key) = unique_key_key(values, cols) else {
                            continue;
                        };
                        if tb.seen[gi].iter().any(|k| k == &key) {
                            return Err(duplicate_error(table, label, values, cols));
                        }
                        let live = tb
                            .index
                            .and_then(|idx| idx.groups.get(gi))
                            .and_then(|m| m.get(&key))
                            .and_then(|h| hist_at(h, ts))
                            .map(|rid| tb.t.visible_at(rid, ts).is_some())
                            .unwrap_or(false);
                        if live {
                            return Err(duplicate_error(table, label, values, cols));
                        }
                        tb.seen[gi].push(key);
                    }
                }
            }
            return Ok(());
        }

        // Only tables touched by update/delete in this batch need inserted rows
        // materialised in the simulator.
        let mut needs_rows: std::collections::HashSet<String> = std::collections::HashSet::new();
        for rec in recs.iter().copied() {
            match rec {
                WalRecord::Update { table, .. } | WalRecord::Delete { table, .. } => {
                    needs_rows.insert(key_dir(table));
                }
                _ => {}
            }
        }

        let mut sims: BTreeMap<String, BatchSim> = BTreeMap::new();
        let exists = |sims: &mut BTreeMap<String, BatchSim>, table: &str| -> bool {
            let kc = table_key(table);
            let k = kc.as_ref();
            match sims.get(k) {
                Some(sim) if sim.dropped => false,
                Some(sim) if sim.created => true,
                _ => self.tables.contains_key(k),
            }
        };

        for rec in recs.iter().copied() {
            match rec {
                WalRecord::CreateTable(schema) => {
                    let k = key_dir(&schema.name);
                    if exists(&mut sims, &schema.name) {
                        return Err(MysqlError::new(
                            1050,
                            "42S01",
                            format!("Table '{}' already exists", schema.name),
                        ));
                    }
                    let sim = sims.entry(k).or_default();
                    sim.created = true;
                    sim.dropped = false;
                    sim.truncated = false;
                    sim.schema = Some(schema.clone());
                }
                WalRecord::CreateDatabase { name } => {
                    if self.database_exists(name) {
                        return Err(MysqlError::new(
                            1007,
                            "HY000",
                            format!("Can't create database '{}'; database exists", name),
                        ));
                    }
                }
                WalRecord::DropDatabase { name } => {
                    if !self.database_exists(name) {
                        return Err(MysqlError::new(
                            1008,
                            "HY000",
                            format!("Can't drop database '{}'; database doesn't exist", name),
                        ));
                    }
                }
                WalRecord::CreateUser(user) => {
                    if self.get_user(&user.name).is_some() {
                        return Err(MysqlError::new(
                            1396,
                            "HY000",
                            format!(
                                "Operation CREATE USER failed for '{}'@'{}'",
                                user.name, user.host
                            ),
                        ));
                    }
                }
                WalRecord::DropUser { name } => {
                    if self.get_user(name).is_none() {
                        return Err(MysqlError::new(
                            1396,
                            "HY000",
                            format!("Operation DROP USER failed for '{}'", name),
                        ));
                    }
                }
                WalRecord::ReplaceUser(_) => {}
                WalRecord::SetGlobalIsolation { .. } => {}
                WalRecord::AlterTable(schema) => {
                    if !exists(&mut sims, &schema.name) {
                        return Err(table_not_found("yasql", &schema.name));
                    }
                    let sim = sims.entry(key_dir(&schema.name)).or_default();
                    sim.schema = Some(schema.clone());
                }
                WalRecord::DropTable(name) => {
                    if !exists(&mut sims, name) {
                        return Err(MysqlError::new(
                            1051,
                            "42S02",
                            format!("Unknown table '{}'", name),
                        ));
                    }
                    let sim = sims.entry(key_dir(name)).or_default();
                    sim.dropped = true;
                    sim.removed.clear();
                    sim.added.clear();
                    sim.rows.clear();
                }
                WalRecord::Truncate(name) => {
                    if !exists(&mut sims, name) {
                        return Err(table_not_found("yasql", name));
                    }
                    let sim = sims.entry(key_dir(name)).or_default();
                    sim.truncated = true;
                    sim.removed.clear();
                    sim.added.clear();
                    sim.rows.clear();
                }
                WalRecord::Insert { table, rows } => {
                    if !exists(&mut sims, table) {
                        return Err(table_not_found("yasql", table));
                    }
                    let kc = table_key(table);
                    let k = kc.as_ref();
                    let live_t = self.tables.get(k);
                    let batch_groups = sims
                        .get(k)
                        .and_then(|s| s.schema.as_ref())
                        .map(|sc| sc.unique_groups());
                    let groups: &[(String, Vec<usize>)] = match &batch_groups {
                        Some(g) => g.as_slice(),
                        None => &live_t
                            .ok_or_else(|| table_not_found("yasql", table))?
                            .unique_specs,
                    };
                    let live_index = self.indexes.get(k);
                    if !sims.contains_key(k) {
                        sims.insert(k.to_string(), BatchSim::default());
                    }
                    let sim = sims.get_mut(k).expect("just inserted");
                    let ts = self.commit_ts;
                    for (id, values) in rows {
                        for (gi, (label, cols)) in groups.iter().enumerate() {
                            let Some(key) = unique_key_key(values, cols) else {
                                continue;
                            };
                            let removed_has = sim
                                .removed
                                .get(&gi)
                                .map(|r| r.contains(&key))
                                .unwrap_or(false);
                            let added_has = sim
                                .added
                                .get(&gi)
                                .map(|a| a.contains(&key))
                                .unwrap_or(false);
                            let live_conflict = !sim.truncated
                                && !sim.created
                                && live_index
                                    .and_then(|idx| idx.groups.get(gi))
                                    .and_then(|m| m.get(&key))
                                    .and_then(|h| hist_at(h, ts))
                                    .map(|rid| {
                                        live_t
                                            .map(|t| t.visible_at(rid, ts).is_some())
                                            .unwrap_or(false)
                                    })
                                    .unwrap_or(false)
                                && !removed_has;
                            if live_conflict || added_has {
                                return Err(duplicate_error(table, label, values, cols));
                            }
                            sim.added.entry(gi).or_default().insert(key);
                        }
                        if needs_rows.contains(k) {
                            sim.rows.insert(*id, values.clone());
                            sim.deleted.remove(id);
                        }
                    }
                }
                WalRecord::Update { table, changes } => {
                    if !exists(&mut sims, table) {
                        return Err(table_not_found("yasql", table));
                    }
                    let kc = table_key(table);
                    let k = kc.as_ref();
                    let live_t = self.tables.get(k);
                    let batch_groups = sims
                        .get(k)
                        .and_then(|s| s.schema.as_ref())
                        .map(|sc| sc.unique_groups());
                    let groups: &[(String, Vec<usize>)] = match &batch_groups {
                        Some(g) => g.as_slice(),
                        None => &live_t
                            .ok_or_else(|| table_not_found("yasql", table))?
                            .unique_specs,
                    };
                    let live_index = self.indexes.get(k);
                    if !sims.contains_key(k) {
                        sims.insert(k.to_string(), BatchSim::default());
                    }
                    let sim = sims.get_mut(k).expect("just inserted");
                    let ts = self.commit_ts;
                    for (id, patch) in changes {
                        // Updates that do not modify any unique-key column
                        // cannot create a duplicate key; skip row/key work.
                        let touches_unique = groups.iter().any(|(_, cols)| {
                            cols.iter().any(|c| patch.iter().any(|(i, _)| i == c))
                        });
                        if !touches_unique {
                            continue;
                        }
                        let current = match sim.rows.get(id) {
                            Some(r) => Some(r.clone()),
                            None if sim.deleted.contains(id) => None,
                            None => self.row_by_id(table, *id).map(|r| r.values),
                        };
                        let Some(old) = current else { continue };
                        let mut new_row = old.clone();
                        for (idx, value) in patch {
                            if *idx < new_row.len() {
                                new_row[*idx] = value.clone();
                            }
                        }
                        for (gi, (label, cols)) in groups.iter().enumerate() {
                            let old_key = unique_key_key(&old, cols);
                            let new_key = unique_key_key(&new_row, cols);
                            if old_key == new_key {
                                continue;
                            }
                            let added = sim.added.entry(gi).or_default();
                            let removed = sim.removed.entry(gi).or_default();
                            if let Some(k) = &old_key {
                                removed.insert(k.clone());
                                added.remove(k);
                            }
                            if let Some(k) = &new_key {
                                let live_conflict = !sim.truncated
                                    && !sim.created
                                    && live_index
                                        .and_then(|idx| idx.groups.get(gi))
                                        .and_then(|m| m.get(k))
                                        .and_then(|h| hist_at(h, ts))
                                        .map(|rid| {
                                            live_t
                                                .map(|t| t.visible_at(rid, ts).is_some())
                                                .unwrap_or(false)
                                        })
                                        .unwrap_or(false)
                                    && !removed.contains(k);
                                if live_conflict || added.contains(k) {
                                    return Err(duplicate_error(table, label, &new_row, cols));
                                }
                                added.insert(k.clone());
                            }
                        }
                        if needs_rows.contains(k) {
                            sim.rows.insert(*id, new_row);
                        }
                    }
                }
                WalRecord::Delete { table, ids } => {
                    if !exists(&mut sims, table) {
                        return Err(table_not_found("yasql", table));
                    }
                    let kc = table_key(table);
                    let k = kc.as_ref();
                    let live_t = self.tables.get(k);
                    let batch_groups = sims
                        .get(k)
                        .and_then(|s| s.schema.as_ref())
                        .map(|sc| sc.unique_groups());
                    let groups: &[(String, Vec<usize>)] = match &batch_groups {
                        Some(g) => g.as_slice(),
                        None => &live_t
                            .ok_or_else(|| table_not_found("yasql", table))?
                            .unique_specs,
                    };
                    if !sims.contains_key(k) {
                        sims.insert(k.to_string(), BatchSim::default());
                    }
                    let sim = sims.get_mut(k).expect("just inserted");
                    for id in ids {
                        let current = match sim.rows.remove(id) {
                            Some(r) => Some(r),
                            None => self.row_by_id(table, *id).map(|r| r.values),
                        };
                        let Some(row) = current else { continue };
                        for (gi, (_, cols)) in groups.iter().enumerate() {
                            if let Some(k) = unique_key_key(&row, cols) {
                                sim.added.entry(gi).or_default().remove(&k);
                                sim.removed.entry(gi).or_default().insert(k);
                            }
                        }
                        sim.deleted.insert(*id);
                    }
                }
                WalRecord::AllocateIds { table, .. }
                | WalRecord::Increment { table, .. } => {
                    if !exists(&mut sims, table) {
                        return Err(table_not_found("yasql", table));
                    }
                }
                WalRecord::CreateView { name, .. } => {
                    let k = key_dir(name);
                    if self.tables.contains_key(&k) || self.views.contains_key(&k) {
                        return Err(MysqlError::new(
                            1050,
                            "42S01",
                            format!("Table '{}' already exists", name),
                        ));
                    }
                }
                WalRecord::ReplaceView { .. } => {}
                WalRecord::DropView { name } => {
                    if !self.views.contains_key(&key_dir(name)) {
                        return Err(MysqlError::new(
                            1051,
                            "42S02",
                            format!("Unknown table '{}'", name),
                        ));
                    }
                }
                WalRecord::CreateTrigger { name, table, .. } => {
                    if self.triggers.contains_key(&key_dir(name)) {
                        return Err(MysqlError::new(1359, "HY000", "Trigger already exists"));
                    }
                    if !exists(&mut sims, table) {
                        return Err(table_not_found("yasql", table));
                    }
                }
                WalRecord::DropTrigger { name } => {
                    if !self.triggers.contains_key(&key_dir(name)) {
                        return Err(MysqlError::new(1360, "HY000", "Trigger does not exist"));
                    }
                }
                WalRecord::CreateRoutine { name, kind, .. } => {
                    if self.routines.contains_key(&routine_key(name, kind)) {
                        return Err(MysqlError::new(
                            1304,
                            "42000",
                            format!("{} {} already exists", kind, name),
                        ));
                    }
                }
                WalRecord::DropRoutine { name, kind } => {
                    if !self.routines.contains_key(&routine_key(name, kind)) {
                        return Err(MysqlError::new(
                            1305,
                            "42000",
                            format!("{} {} does not exist", kind, name),
                        ));
                    }
                }
                WalRecord::Txn(_) => {
                    return Err(MysqlError::new(1105, "HY000", "nested txn record"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast_wal::WalRecord;
    use yasql_storage_api::IndexDef;
    use yasql_core::types::Column;

    fn int(n: i64) -> Value {
        Value::Int(n)
    }

    fn schema() -> TableSchema {
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        let mut sc = TableSchema::new(
            "t",
            vec![id, Column::new("w", DataType::Int), Column::new("v", DataType::VarChar(16))],
        );
        sc.indexes.push(IndexDef {
            name: "idx_t_w".to_string(),
            columns: vec![1],
            unique: false,
            prefixes: vec![None],
        });
        sc.uniques.push(vec![2]);
        sc
    }

    #[test]
    fn fast_state_topk_mvcc_versions_and_gc() {
        let mut s = FastState::new();
        s.create_table(schema()).unwrap();
        let rows = (1..=6)
            .map(|i| (i as RowId, vec![int(i), int(i % 2), Value::Str(format!("r{}", i))]))
            .collect();
        s.insert_with_ids_unchecked("t", rows).unwrap();
        let ts = s.current_ts();
        let top = s
            .index_eq_topk_by_col_at("t", &[1], &[int(0)], ts, 0, true, 2)
            .expect("topk");
        let ids: Vec<RowId> = top.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![6, 4]);

        let snap = s.current_ts();
        s.register_snapshot(snap);
        s.update("t", &[(2, vec![(1, int(1)), (2, Value::Str("changed".into()))])])
            .unwrap();
        assert_eq!(s.row_by_id_at("t", 2, snap).unwrap().values[2], Value::Str("r2".into()));
        assert_eq!(s.row_by_id("t", 2).unwrap().values[2], Value::Str("changed".into()));
        let after = s
            .index_eq_topk_by_col_at("t", &[1], &[int(0)], s.current_ts(), 0, true, 1)
            .unwrap();
        assert_eq!(after.iter().map(|r| r.id).collect::<Vec<_>>(), vec![6]);
        s.delete("t", &[3]).unwrap();
        assert!(s.row_by_id("t", 3).is_none());
        s.gc();
        assert_eq!(s.row_by_id_at("t", 2, snap).unwrap().values[2], Value::Str("r2".into()));
        s.unregister_snapshot(snap);
        s.gc();
        assert_eq!(s.row_by_id("t", 2).unwrap().values[2], Value::Str("changed".into()));
    }

    #[test]
    fn fast_state_batch_validation_and_schema_objects() {
        let mut s = FastState::new();
        s.create_table(schema()).unwrap();
        let dup = WalRecord::Insert {
            table: "t".to_string(),
            rows: vec![
                (1, vec![int(1), int(0), Value::Str("a".into())]),
                (2, vec![int(1), int(0), Value::Str("b".into())]),
            ],
        };
        let err = s.validate_batch(&[dup]).unwrap_err();
        assert_eq!(err.code, 1062);
        // In-batch unique constraint conflicts (code unique) also fail validation.
        let dup_code = WalRecord::Insert {
            table: "t".to_string(),
            rows: vec![
                (1, vec![int(1), int(0), Value::Str("same".into())]),
                (2, vec![int(2), int(0), Value::Str("same".into())]),
            ],
        };
        assert_eq!(s.validate_batch(&[dup_code]).unwrap_err().code, 1062);
        s.insert_with_ids_unchecked(
            "t",
            vec![(1, vec![int(1), int(0), Value::Str("a".into())])],
        )
        .unwrap();
        let inc = WalRecord::Increment {
            table: "t".to_string(),
            key_cols: vec![0],
            key_values: vec![int(1)],
            changes: vec![(1, 5)],
        };
        s.validate_batch(std::slice::from_ref(&inc)).unwrap();
        s.apply_txn_ops(&[inc]).unwrap();
        assert_eq!(s.row_by_id("t", 1).unwrap().values[1], int(5));
        s.create_view(ViewDef {
            name: "v".to_string(),
            columns: vec![],
            query_sql: "SELECT * FROM t".to_string(),
        })
        .unwrap();
        s.create_trigger(TriggerDef {
            name: "tr".to_string(),
            table: "t".to_string(),
            timing: "BEFORE".to_string(),
            event: "INSERT".to_string(),
            body_sql: "SET NEW.w = 1".to_string(),
        })
        .unwrap();
        s.create_routine(RoutineDef {
            name: "p".to_string(),
            kind: "PROCEDURE".to_string(),
            params_sql: "()".to_string(),
            returns_sql: None,
            body_sql: "BEGIN END".to_string(),
        })
        .unwrap();
        assert!(s.needs_implicit_txn("t"));
        assert_eq!(s.list_views().len(), 1);
        assert_eq!(s.triggers_for_table("t").len(), 1);
        assert_eq!(s.list_routines().len(), 1);
    }

    #[test]
    fn fast_state_visit_helpers_preserve_topk_unique_and_propagate_errors() {
        let mut s = FastState::new();
        s.create_table(schema()).unwrap();
        let rows = (1..=6)
            .map(|i| (i as RowId, vec![int(i), int(i % 2), Value::Str(format!("r{}", i))]))
            .collect();
        s.insert_with_ids_unchecked("t", rows).unwrap();
        let ts = s.current_ts();
        let mut topk = Vec::new();
        let res = s.visit_index_eq_topk_by_col_at(
            "t",
            &[1],
            &[int(0)],
            ts,
            0,
            true,
            2,
            &mut |vals| {
                topk.push(vals[0].clone());
                Ok(())
            },
        );
        assert!(matches!(res, Some(Ok(()))));
        assert_eq!(topk, vec![int(6), int(4)]);

        let mut unique = None;
        let res = s.visit_unique_row_at("t", &[0], &[int(2)], ts, &mut |vals| {
            unique = Some(vals[2].clone());
            Ok(())
        });
        assert!(matches!(res, Some(Ok(()))));
        assert_eq!(unique, Some(Value::Str("r2".into())));

        s.update("t", &[(2, vec![(1, int(1)), (2, Value::Str("changed".into()))])])
            .unwrap();
        let mut changed = None;
        let res = s.visit_unique_row_at("t", &[0], &[int(2)], s.current_ts(), &mut |vals| {
            changed = Some(vals[2].clone());
            Ok(())
        });
        assert!(matches!(res, Some(Ok(()))));
        assert_eq!(changed, Some(Value::Str("changed".into())));

        let res = s.visit_index_eq_topk_by_col_at(
            "t",
            &[1],
            &[int(0)],
            s.current_ts(),
            0,
            true,
            2,
            &mut |_| Err(std::io::Error::other("boom")),
        );
        assert!(matches!(res, Some(Err(_))), "visitor I/O error must propagate");
    }
}
