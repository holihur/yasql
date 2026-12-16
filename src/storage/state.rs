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
use crate::types::{DataType, IsolationLevel, MysqlError, SqlResult, Value};

pub type Ts = u64;

#[derive(Debug, Clone)]
pub(crate) struct MemTable {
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

fn index_key(row: &[Value], cols: &[usize]) -> Vec<KeyPart> {
    cols.iter()
        .map(|c| super::key_part(row.get(*c).unwrap_or(&Value::Null)))
        .collect()
}

fn keypart_to_value(kp: &KeyPart, ty: &DataType) -> Value {
    match kp {
        KeyPart::Null => Value::Null,
        KeyPart::Int(i) => Value::Int(*i),
        KeyPart::Double(bits) => Value::Double(f64::from_bits(*bits)),
        KeyPart::Bytes(b) => Value::Bytes(b.clone()),
        KeyPart::Str(s) => match ty {
            DataType::Decimal { scale, .. } => {
                crate::types::parse_decimal(&Value::Str(s.clone()), *scale)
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

fn prune_bool_hist(hist: &mut BTreeMap<Ts, bool>, min: Ts) {
    if hist.len() > 1 {
        let keep = hist.range(..=min).next_back().map(|(k, _)| *k);
        let remove: Vec<Ts> = hist
            .keys()
            .copied()
            .filter(|t| *t < min && Some(*t) != keep)
            .collect();
        for t in remove {
            hist.remove(&t);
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
            if let Some(key) = unique_key(values, cols) {
                ti.groups[gi]
                    .entry(key)
                    .or_default()
                    .insert(ts, Some(*id));
            }
            if cols.len() == 1 {
                let part = super::key_part(values.get(cols[0]).unwrap_or(&Value::Null));
                if part != KeyPart::Null {
                    ti.ranges[gi]
                        .entry(part)
                        .or_default()
                        .insert(ts, Some(*id));
                }
            }
        }
        for (si, cols) in lookup_cols.iter().enumerate() {
            let key = index_key(values, cols);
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

#[derive(Debug, Clone, Default)]
pub(crate) struct State {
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

fn hist_at<T: Clone>(hist: &BTreeMap<Ts, Option<T>>, snap: Ts) -> Option<T> {
    hist.range(..=snap).next_back().and_then(|(_, v)| v.clone())
}

/// Keep every entry newer than `min` plus the newest entry at/before `min`.
fn prune_hist<T>(hist: &mut BTreeMap<Ts, Option<T>>, min: Ts) {
    if hist.len() > 1 {
        let keep = hist.range(..=min).next_back().map(|(k, _)| *k);
        let remove: Vec<Ts> = hist
            .keys()
            .copied()
            .filter(|t| *t < min && Some(*t) != keep)
            .collect();
        for t in remove {
            hist.remove(&t);
        }
    }
    if hist.len() == 1 {
        if let Some((&k, v)) = hist.iter().next() {
            if k <= min && v.is_none() {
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

pub(crate) fn conflict_error() -> MysqlError {
    MysqlError::new(
        1213,
        "40001",
        "Transaction conflict: row was modified by another transaction; try restarting transaction",
    )
}

impl State {
    pub fn new() -> State {
        let mut st = State::default();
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

    pub(crate) fn new_empty() -> State {
        State::default()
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
                    for vals in hist.values_mut().flatten() {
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
            t.unique_cols = u;
            t.schema = schema;
        } else {
            let t = self.tables.get_mut(&k).unwrap();
            t.unique_cols = new_unique_cols;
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
        self.tables.insert(
            k.clone(),
            MemTable {
                schema,
                rows: BTreeMap::new(),
                next_row_id: 1,
                next_auto: 1,
                truncates: Vec::new(),
                unique_cols,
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
                let Some((ts, Some(values))) = hist.last_key_value() else {
                    continue;
                };
                if let Some(trunc_ts) = last_trunc {
                    if *ts <= trunc_ts {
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
            let mut parts = Vec::with_capacity(cols.len());
            for v in values {
                let part = super::key_part(v);
                if part == KeyPart::Null {
                    return None; // NULL keys are not indexed
                }
                parts.push(part);
            }
            let hist = index.groups.get(gi)?.get(&parts)?;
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
            let lo_key = lo.map(|(v, _)| super::key_part(v));
            let hi_key = hi.map(|(v, _)| super::key_part(v));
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
        let specs = secondary_specs(&t.schema);
        let pos = specs
            .iter()
            .position(|cols| cols.as_slice() == index_cols)?;
        let map = index.secondary.get(pos)?;
        let prefix: Vec<KeyPart> = values.iter().map(super::key_part).collect();
        let mut out = Vec::new();
        for (key, rowhist) in map.range(prefix.clone()..) {
            if !key.starts_with(&prefix) {
                break;
            }
            for (rid, hist) in rowhist {
                if hist_at_bool(hist, snap) && t.visible_at(*rid, snap).is_some() {
                    out.push(*rid);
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
        let specs = secondary_specs(&t.schema);
        let pos = specs
            .iter()
            .position(|cols| cols.as_slice() == index_cols)?;
        let map = index.secondary.get(pos)?;
        let prefix: Vec<KeyPart> = prefix_values.iter().map(super::key_part).collect();
        let lo_part = lo.map(|(v, inc)| (super::key_part(v), inc));
        let hi_part = hi.map(|(v, inc)| (super::key_part(v), inc));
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
        if prefix.is_empty() && index_cols.len() == 1 {
            use std::ops::Bound;
            let start = match lo_part {
                Some((ref v, true)) => Bound::Included(vec![v.clone()]),
                Some((ref v, false)) => Bound::Excluded(vec![v.clone()]),
                None => Bound::Unbounded,
            };
            let end = match hi_part {
                Some((ref v, true)) => Bound::Included(vec![v.clone()]),
                Some((ref v, false)) => Bound::Excluded(vec![v.clone()]),
                None => Bound::Unbounded,
            };
            for (_key, rowhist) in map.range((start, end)) {
                for (rid, hist) in rowhist {
                    if hist_at_bool(hist, snap) && t.visible_at(*rid, snap).is_some() {
                        out.push(*rid);
                    }
                }
            }
        } else if prefix.is_empty() {
            for (key, rowhist) in map.iter() {
                let Some(kp) = key.first() else {
                    continue;
                };
                if !in_range(kp) {
                    continue;
                }
                for (rid, hist) in rowhist {
                    if hist_at_bool(hist, snap) && t.visible_at(*rid, snap).is_some() {
                        out.push(*rid);
                    }
                }
            }
        } else {
            for (key, rowhist) in map.range(prefix.clone()..) {
                if !key.starts_with(&prefix) {
                    break;
                }
                let Some(kp) = key.get(prefix.len()) else {
                    continue;
                };
                if !in_range(kp) {
                    continue;
                }
                for (rid, hist) in rowhist {
                    if hist_at_bool(hist, snap) && t.visible_at(*rid, snap).is_some() {
                        out.push(*rid);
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
        let decode = |key: &[KeyPart]| -> Vec<Value> {
            let mut vals = vec![Value::Null; schema.columns.len()];
            for (ci, col) in cols.iter().enumerate() {
                if let (Some(kp), Some(c)) = (key.get(ci), schema.columns.get(*col)) {
                    vals[*col] = keypart_to_value(kp, &c.ty);
                }
            }
            vals
        };
        let prefix: Vec<KeyPart> = prefix_values.iter().map(super::key_part).collect();
        let lo_part = lo.map(|(v, inc)| (super::key_part(v), inc));
        let hi_part = hi.map(|(v, inc)| (super::key_part(v), inc));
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
                    if !prefix.is_empty() && *kp != prefix[0] {
                        return;
                    }
                    if (lo_part.is_some() || hi_part.is_some()) && !in_range(kp) {
                        return;
                    }
                    if let Some(id) = hist_at(hist, snap) {
                        if t.visible_at(id, snap).is_some() {
                            out.push((id, decode(std::slice::from_ref(kp))));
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
        let mut visit = |key: &[KeyPart], rowhist: &SecondaryRowHist| {
            if !prefix.is_empty() && !key.starts_with(&prefix) {
                return;
            }
            if let Some(kp) = key.get(prefix.len()) {
                if (lo_part.is_some() || hi_part.is_some()) && !in_range(kp) {
                    return;
                }
            } else if lo_part.is_some() || hi_part.is_some() {
                return;
            }
            for (rid, hist) in rowhist {
                if hist_at_bool(hist, snap) && t.visible_at(*rid, snap).is_some() {
                    out.push((*rid, decode(key)));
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
        let k = key_dir(table);
        let groups: Vec<Vec<usize>> = self
            .tables
            .get(&k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .unique_cols
            .clone();
        let snap = self.commit_ts;
        let sec_cols: Vec<Vec<usize>> = {
            let schema_ref = &self
                .tables
                .get(&k)
                .ok_or_else(|| table_not_found("yasql", table))?
                .schema;
            if has_secondary_specs(schema_ref) {
                secondary_specs(schema_ref)
            } else {
                Vec::new()
            }
        };

        let mut stale: Vec<(usize, Vec<KeyPart>)> = Vec::new();
        let mut index_entries: Vec<(usize, Vec<KeyPart>, RowId)> = Vec::new();
        let mut range_entries: Vec<(usize, KeyPart, RowId)> = Vec::new();
        let mut range_stale: Vec<(usize, KeyPart)> = Vec::new();
        let mut sec_entries: Vec<(usize, bool, Vec<KeyPart>, RowId)> = Vec::new();

        {
            let t = self
                .tables
                .get_mut(&k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            let auto_idx = t.schema.auto_increment_column();
            for (id, values) in rows {
                let old = t.visible_at(id, snap).cloned();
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
                for (gi, cols) in groups.iter().enumerate() {
                    let old_key = old.as_ref().and_then(|r| unique_key(r, cols));
                    let new_key = unique_key(&values, cols);
                    if old_key != new_key {
                        if let Some(ok) = old_key {
                            stale.push((gi, ok));
                        }
                    }
                    if let Some(nk) = new_key {
                        index_entries.push((gi, nk, id));
                    }
                    if cols.len() == 1 {
                        let old_part = old.as_ref().map(|r| {
                            super::key_part(r.get(cols[0]).unwrap_or(&Value::Null))
                        });
                        let new_part = super::key_part(values.get(cols[0]).unwrap_or(&Value::Null));
                        if old_part != Some(new_part.clone()) {
                            if let Some(op) = old_part {
                                if op != KeyPart::Null {
                                    range_stale.push((gi, op));
                                }
                            }
                        }
                        if new_part != KeyPart::Null {
                            range_entries.push((gi, new_part, id));
                        }
                    }
                }
                for (si, cols) in sec_cols.iter().enumerate() {
                    let old_key = old.as_ref().map(|r| index_key(r, cols));
                    let new_key = index_key(&values, cols);
                    if old_key.as_ref() != Some(&new_key) {
                        if let Some(ok) = old_key {
                            sec_entries.push((si, false, ok, id));
                        }
                        sec_entries.push((si, true, new_key, id));
                    }
                }
                t.rows.entry(id).or_default().insert(ts, Some(values));
            }
        }
        if let Some(index) = self.indexes.get_mut(&k) {
            for (gi, key) in &stale {
                if let Some(m) = index.groups.get_mut(*gi) {
                    m.entry(key.clone()).or_default().insert(ts, None);
                }
            }
            for (gi, key) in &range_stale {
                if let Some(m) = index.ranges.get_mut(*gi) {
                    m.entry(key.clone()).or_default().insert(ts, None);
                }
            }
            for (gi, key, id) in index_entries {
                if let Some(m) = index.groups.get_mut(gi) {
                    m.entry(key).or_default().insert(ts, Some(id));
                }
            }
            for (gi, key, id) in range_entries {
                if let Some(m) = index.ranges.get_mut(gi) {
                    m.entry(key).or_default().insert(ts, Some(id));
                }
            }
            for (si, present, key, id) in sec_entries {
                if let Some(m) = index.secondary.get_mut(si) {
                    m.entry(key)
                        .or_default()
                        .entry(id)
                        .or_default()
                        .insert(ts, present);
                }
            }
        }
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
            let mut seen: HashMap<Vec<KeyPart>, RowId> = HashMap::new();
            for &id in t.rows.keys() {
                if skip.contains(&id) {
                    continue;
                }
                if let Some(row) = t.visible_at(id, ts) {
                    if let Some(k) = unique_key(row, cols) {
                        seen.entry(k).or_insert(id);
                    }
                }
            }
            for (id, row) in candidates {
                if let Some(k) = unique_key(row, cols) {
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
        let k = key_dir(table);
        let groups: Vec<Vec<usize>> = self
            .tables
            .get(&k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .unique_cols
            .clone();
        let snap = self.commit_ts;
        let sec_cols: Vec<Vec<usize>> = {
            let schema_ref = &self
                .tables
                .get(&k)
                .ok_or_else(|| table_not_found("yasql", table))?
                .schema;
            if has_secondary_specs(schema_ref) {
                secondary_specs(schema_ref)
            } else {
                Vec::new()
            }
        };

        let mut stale: Vec<(usize, Vec<KeyPart>)> = Vec::new();
        let mut stale_ranges: Vec<(usize, KeyPart)> = Vec::new();
        let mut fresh: Vec<(usize, Vec<KeyPart>, RowId)> = Vec::new();
        let mut fresh_ranges: Vec<(usize, KeyPart, RowId)> = Vec::new();
        let mut sec_stale: Vec<(usize, Vec<KeyPart>, RowId)> = Vec::new();
        let mut sec_fresh: Vec<(usize, Vec<KeyPart>, RowId)> = Vec::new();
        let mut staged: Vec<(RowId, Vec<Value>)> = Vec::new();

        {
            let t = self
                .tables
                .get(&k)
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
                    let old_key = unique_key(&old, cols);
                    let new_key = unique_key(&new_row, cols);
                    if old_key != new_key {
                        if let Some(ok) = old_key {
                            stale.push((gi, ok));
                        }
                        if let Some(nk) = new_key {
                            fresh.push((gi, nk, *id));
                        }
                    }
                    if cols.len() == 1 {
                        let op = super::key_part(old.get(cols[0]).unwrap_or(&Value::Null));
                        let np = super::key_part(new_row.get(cols[0]).unwrap_or(&Value::Null));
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
                for (si, cols) in sec_cols.iter().enumerate() {
                    let old_key = index_key(&old, cols);
                    let new_key = index_key(&new_row, cols);
                    if old_key != new_key {
                        sec_stale.push((si, old_key, *id));
                        sec_fresh.push((si, new_key, *id));
                    }
                }
                staged.push((*id, new_row));
            }
        }
        let affected = staged.len() as u64;
        {
            let t = self
                .tables
                .get_mut(&k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for (id, new_row) in staged {
                t.rows.entry(id).or_default().insert(ts, Some(new_row));
            }
        }
        if let Some(index) = self.indexes.get_mut(&k) {
            for (gi, key) in &stale {
                if let Some(m) = index.groups.get_mut(*gi) {
                    m.entry(key.clone()).or_default().insert(ts, None);
                }
            }
            for (gi, key) in &stale_ranges {
                if let Some(m) = index.ranges.get_mut(*gi) {
                    m.entry(key.clone()).or_default().insert(ts, None);
                }
            }
            for (gi, key, id) in fresh {
                if let Some(m) = index.groups.get_mut(gi) {
                    m.entry(key).or_default().insert(ts, Some(id));
                }
            }
            for (gi, key, id) in fresh_ranges {
                if let Some(m) = index.ranges.get_mut(gi) {
                    m.entry(key).or_default().insert(ts, Some(id));
                }
            }
            for (si, key, id) in sec_stale {
                if let Some(m) = index.secondary.get_mut(si) {
                    m.entry(key)
                        .or_default()
                        .entry(id)
                        .or_default()
                        .insert(ts, false);
                }
            }
            for (si, key, id) in sec_fresh {
                if let Some(m) = index.secondary.get_mut(si) {
                    m.entry(key)
                        .or_default()
                        .entry(id)
                        .or_default()
                        .insert(ts, true);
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
        let k = key_dir(table);
        let groups: Vec<Vec<usize>> = self
            .tables
            .get(&k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .unique_cols
            .clone();
        let snap = self.commit_ts;
        let sec_cols: Vec<Vec<usize>> = {
            let schema_ref = &self
                .tables
                .get(&k)
                .ok_or_else(|| table_not_found("yasql", table))?
                .schema;
            if has_secondary_specs(schema_ref) {
                secondary_specs(schema_ref)
            } else {
                Vec::new()
            }
        };
        let mut removed: Vec<(usize, Vec<KeyPart>)> = Vec::new();
        let mut removed_ranges: Vec<(usize, KeyPart)> = Vec::new();
        let mut removed_sec: Vec<(usize, Vec<KeyPart>, RowId)> = Vec::new();
        let mut staged: Vec<RowId> = Vec::new();
        {
            let t = self
                .tables
                .get(&k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for id in ids {
                let Some(row_ref) = t.visible_at(*id, snap) else {
                    continue;
                };
                let row = row_ref.clone();
                for (gi, cols) in groups.iter().enumerate() {
                    if let Some(key) = unique_key(&row, cols) {
                        removed.push((gi, key));
                    }
                    if cols.len() == 1 {
                        let part = super::key_part(row.get(cols[0]).unwrap_or(&Value::Null));
                        if part != KeyPart::Null {
                            removed_ranges.push((gi, part));
                        }
                    }
                }
                for (si, cols) in sec_cols.iter().enumerate() {
                    removed_sec.push((si, index_key(&row, cols), *id));
                }
                staged.push(*id);
            }
        }
        let affected = staged.len() as u64;
        {
            let t = self
                .tables
                .get_mut(&k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for id in staged {
                t.rows.entry(id).or_default().insert(ts, None);
            }
        }
        if let Some(index) = self.indexes.get_mut(&k) {
            for (gi, key) in removed {
                if let Some(m) = index.groups.get_mut(gi) {
                    m.entry(key).or_default().insert(ts, None);
                }
            }
            for (gi, key) in removed_ranges {
                if let Some(m) = index.ranges.get_mut(gi) {
                    m.entry(key).or_default().insert(ts, None);
                }
            }
            for (si, key, id) in removed_sec {
                if let Some(m) = index.secondary.get_mut(si) {
                    m.entry(key)
                        .or_default()
                        .entry(id)
                        .or_default()
                        .insert(ts, false);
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
            Some(hist) => hist
                .range((
                    std::ops::Bound::Excluded(snapshot_ts),
                    std::ops::Bound::Unbounded,
                ))
                .next()
                .is_some(),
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
        self.gc();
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
            for hist in t.rows.values_mut() {
                prune_hist(hist, min);
            }
            t.rows.retain(|_, h| !h.is_empty());
            prune_truncates(&mut t.truncates, min);
        }
        for idx in self.indexes.values_mut() {
            for m in &mut idx.groups {
                for h in m.values_mut() {
                    prune_hist(h, min);
                }
                m.retain(|_, h| !h.is_empty());
            }
            for m in &mut idx.ranges {
                for h in m.values_mut() {
                    prune_hist(h, min);
                }
                m.retain(|_, h| !h.is_empty());
            }
            for m in &mut idx.secondary {
                for rh in m.values_mut() {
                    for h in rh.values_mut() {
                        prune_bool_hist(h, min);
                    }
                    rh.retain(|_, h| !h.is_empty());
                }
                m.retain(|_, rh| !rh.is_empty());
            }
        }
        self.last_gc_ts = self.commit_ts;
    }

    pub fn gc_if_needed(&mut self) {
        if self.active_snapshots.is_empty()
            && self.commit_ts.saturating_sub(self.last_gc_ts) >= 256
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
    ) -> SqlResult<Vec<super::wal::WalRecord>> {
        use super::wal::WalRecord;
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
            super::validate_unique_state(&commit.schema, &after)?;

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
    pub fn apply_txn_ops(&mut self, ops: &[super::wal::WalRecord]) -> SqlResult<()> {
        use super::wal::WalRecord;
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
    removed: HashMap<usize, std::collections::HashSet<Vec<KeyPart>>>,
    /// key tuples added per unique-group index
    added: HashMap<usize, std::collections::HashSet<Vec<KeyPart>>>,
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

impl State {
    /// True when `key` exists at the latest committed state for exactly `cols`.
    fn key_exists(&self, table: &str, cols: &[usize], key: &[KeyPart]) -> bool {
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
    pub fn validate_batch(&self, recs: &[super::wal::WalRecord]) -> SqlResult<()> {
        use super::wal::WalRecord;

        let mut sims: BTreeMap<String, BatchSim> = BTreeMap::new();
        let exists = |sims: &mut BTreeMap<String, BatchSim>, table: &str| -> bool {
            match sims.get(&key_dir(table)) {
                Some(sim) if sim.dropped => false,
                Some(sim) if sim.created => true,
                _ => self.has_table(table),
            }
        };

        for rec in recs {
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
                    let schema = sims
                        .get(&key_dir(table))
                        .and_then(|s| s.schema.clone())
                        .or_else(|| self.schema(table))
                        .ok_or_else(|| table_not_found("yasql", table))?;
                    let groups = schema.unique_groups();
                    let sim = sims.entry(key_dir(table)).or_default();
                    for (id, values) in rows {
                        for (gi, (label, cols)) in groups.iter().enumerate() {
                            let Some(key) = unique_key(values, cols) else {
                                continue;
                            };
                            let added = sim.added.entry(gi).or_default();
                            let removed = sim.removed.entry(gi).or_default();
                            let live_conflict = !sim.truncated
                                && self.key_exists(table, cols, &key)
                                && !removed.contains(&key);
                            if live_conflict || added.contains(&key) {
                                return Err(duplicate_error(table, label, values, cols));
                            }
                            added.insert(key);
                        }
                        sim.rows.insert(*id, values.clone());
                        sim.deleted.remove(id);
                    }
                }
                WalRecord::Update { table, changes } => {
                    if !exists(&mut sims, table) {
                        return Err(table_not_found("yasql", table));
                    }
                    let schema = sims
                        .get(&key_dir(table))
                        .and_then(|s| s.schema.clone())
                        .or_else(|| self.schema(table))
                        .ok_or_else(|| table_not_found("yasql", table))?;
                    let groups = schema.unique_groups();
                    let sim = sims.entry(key_dir(table)).or_default();
                    for (id, patch) in changes {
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
                            let old_key = unique_key(&old, cols);
                            let new_key = unique_key(&new_row, cols);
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
                                    && self.key_exists(table, cols, k)
                                    && !removed.contains(k);
                                if live_conflict || added.contains(k) {
                                    return Err(duplicate_error(table, label, &new_row, cols));
                                }
                                added.insert(k.clone());
                            }
                        }
                        sim.rows.insert(*id, new_row);
                    }
                }
                WalRecord::Delete { table, ids } => {
                    if !exists(&mut sims, table) {
                        return Err(table_not_found("yasql", table));
                    }
                    let schema = sims
                        .get(&key_dir(table))
                        .and_then(|s| s.schema.clone())
                        .or_else(|| self.schema(table))
                        .ok_or_else(|| table_not_found("yasql", table))?;
                    let groups = schema.unique_groups();
                    let sim = sims.entry(key_dir(table)).or_default();
                    for id in ids {
                        let current = match sim.rows.remove(id) {
                            Some(r) => Some(r),
                            None => self.row_by_id(table, *id).map(|r| r.values),
                        };
                        let Some(row) = current else { continue };
                        for (gi, (_, cols)) in groups.iter().enumerate() {
                            if let Some(k) = unique_key(&row, cols) {
                                sim.added.entry(gi).or_default().remove(&k);
                                sim.removed.entry(gi).or_default().insert(k);
                            }
                        }
                        sim.deleted.insert(*id);
                    }
                }
                WalRecord::AllocateIds { table, .. } => {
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
    use crate::types::{Column, DataType};

    fn schema() -> TableSchema {
        let mut id = Column::new("id", DataType::Int);
        id.auto_increment = true;
        TableSchema::new("t", vec![id, Column::new("name", DataType::VarChar(8))])
    }

    fn state() -> State {
        let mut s = State::new();
        s.create_table(schema()).unwrap();
        s
    }

    fn int(n: i64) -> Value {
        Value::Int(n)
    }

    #[test]
    fn insert_assigns_ids_and_advances_counters() {
        let mut s = state();
        let out = s
            .insert("t", vec![vec![Value::Int(5), Value::Str("a".into())]])
            .unwrap();
        assert_eq!(out.row_ids, vec![1]);
        assert_eq!(s.next_row_id("t"), Some(2));
        assert_eq!(s.allocate_auto_ids("t", 1).unwrap(), vec![6]);
    }

    #[test]
    fn insert_with_ids_is_idempotent() {
        let mut s = state();
        let rows = vec![
            (10u64, vec![Value::Int(1), Value::Str("a".into())]),
            (11u64, vec![Value::Int(2), Value::Str("b".into())]),
        ];
        s.insert_with_ids_unchecked("t", rows.clone()).unwrap();
        let first = s.scan("t").unwrap();
        s.insert_with_ids_unchecked("t", rows).unwrap();
        let second = s.scan("t").unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 2, "replay must not duplicate rows");
        assert_eq!(s.next_row_id("t"), Some(12));
    }

    #[test]
    fn counters_survive_replay_sequence() {
        let mut s = state();
        s.allocate_auto_ids("t", 2).unwrap();
        s.insert_with_ids_unchecked("t", vec![(1, vec![Value::Int(1), Value::Null])])
            .unwrap();
        s.set_auto_after("t", 1, 2).unwrap();
        assert_eq!(s.allocate_auto_ids("t", 1).unwrap(), vec![3]);
    }

    #[test]
    fn missing_table_errors() {
        let mut s = State::new();
        assert_eq!(s.scan("nope").unwrap_err().code, 1146);
        assert_eq!(s.update("nope", &[]).unwrap_err().code, 1146);
        assert_eq!(s.delete("nope", &[]).unwrap_err().code, 1146);
        assert_eq!(s.truncate("nope").unwrap_err().code, 1146);
        assert_eq!(s.drop_table("nope").unwrap_err().code, 1051);
        assert_eq!(s.allocate_auto_ids("nope", 1).unwrap_err().code, 1146);
        assert_eq!(s.set_auto_after("nope", 1, 1).unwrap_err().code, 1146);
        assert_eq!(s.insert("nope", vec![]).unwrap_err().code, 1146);
        assert!(!s.has_table("nope"));
    }

    #[test]
    fn unique_index_tracks_mutations() {
        let mut s = State::new();
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        s.create_table(TableSchema::new("u", vec![id])).unwrap();
        let cols = vec![0usize];

        s.insert("u", vec![vec![int(1)], vec![int(2)]]).unwrap();
        assert_eq!(s.lookup_unique("u", &cols, &[int(2)]), Some(2));
        assert_eq!(s.lookup_unique("u", &cols, &[int(9)]), None);
        assert_eq!(s.lookup_unique("u", &cols, &[Value::Null]), None);

        // update moves the index entry
        s.update("u", &[(1, vec![(0, int(7))])]).unwrap();
        assert_eq!(s.lookup_unique("u", &cols, &[int(1)]), None);
        assert_eq!(s.lookup_unique("u", &cols, &[int(7)]), Some(1));

        // delete removes it
        s.delete("u", &[2]).unwrap();
        assert_eq!(s.lookup_unique("u", &cols, &[int(2)]), None);

        // truncate clears everything
        s.truncate("u").unwrap();
        assert_eq!(s.lookup_unique("u", &cols, &[int(7)]), None);
    }

    #[test]
    fn validate_batch_matches_sequential_application() {
        use super::super::wal::WalRecord;

        fn schema(name: &str) -> TableSchema {
            let mut id = Column::new("id", DataType::Int);
            id.primary_key = true;
            id.nullable = false;
            let mut code = Column::new("code", DataType::VarChar(8));
            code.unique = true;
            TableSchema::new(name, vec![id, code]).with_uniques(vec![vec![1]])
        }

        // deterministic LCG
        let mut seed = 0x5eed_u64;
        let mut rnd = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) % n
        };

        let mut state = State::new();
        state.create_table(schema("t")).unwrap();

        for round in 0..300 {
            let mut batch: Vec<WalRecord> = Vec::new();
            let n = 1 + rnd(5);
            for _ in 0..n {
                let table = if rnd(2) == 0 { "t" } else { "u" };
                let rec = match rnd(8) {
                    0 => WalRecord::CreateTable(schema(table)),
                    1 => WalRecord::DropTable(table.to_string()),
                    2 => WalRecord::Truncate(table.to_string()),
                    3 | 4 => {
                        let rows = (0..1 + rnd(3))
                            .map(|_| {
                                let id = rnd(6) as i64;
                                let code = if rnd(3) == 0 {
                                    Value::Null
                                } else {
                                    Value::Str(format!("c{}", rnd(4)))
                                };
                                (id as RowId, vec![Value::Int(id), code])
                            })
                            .collect();
                        WalRecord::Insert { table: table.to_string(), rows }
                    }
                    5 => WalRecord::Update {
                        table: table.to_string(),
                        changes: vec![(
                            rnd(6) as RowId,
                            vec![(1, Value::Str(format!("c{}", rnd(4))))],
                        )],
                    },
                    6 => WalRecord::Delete {
                        table: table.to_string(),
                        ids: vec![rnd(6) as RowId],
                    },
                    _ => WalRecord::AllocateIds {
                        table: table.to_string(),
                        first: 1,
                        count: 1,
                    },
                };
                batch.push(rec);
            }

            // reference: apply one by one on a clone
            let mut scratch = state.clone();
            let mut seq_err: Option<u16> = None;
            for rec in &batch {
                let r = match rec {
                    WalRecord::CreateTable(sc) => {
                        if scratch.has_table(&sc.name) {
                            Err(MysqlError::new(1050, "42S01", "exists"))
                        } else {
                            scratch.create_table(sc.clone())
                        }
                    }
                    WalRecord::DropTable(name) => scratch.drop_table(name),
                    WalRecord::Truncate(name) => scratch.truncate(name),
                    WalRecord::Insert { table, rows } => {
                        scratch.insert_with_ids(table, rows.clone()).map(|_| ())
                    }
                    WalRecord::Update { table, changes } => {
                        scratch.update(table, changes).map(|_| ())
                    }
                    WalRecord::Delete { table, ids } => scratch.delete(table, ids).map(|_| ()),
                    WalRecord::AllocateIds { table, first, count } => {
                        scratch.set_auto_after(table, *first, *count)
                    }
                    _ => Ok(()),
                };
                if let Err(e) = r {
                    seq_err = Some(e.code);
                    break;
                }
            }

            let batch_err = state.validate_batch(&batch).err().map(|e| e.code);
            assert_eq!(
                batch_err, seq_err,
                "round {}: batch validation differs from sequential application\n{:?}",
                round, batch
            );

            // advance the live state with the batch (sequentially, so it is a
            // valid reference state for the next round); ignore errors exactly
            // like the applier would never have accepted them
            if seq_err.is_none() {
                state = scratch;
            }
        }
    }

    #[test]
    fn mvcc_snapshot_reads_and_gc() {
        let mut s = State::new();
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        s.create_table(TableSchema::new(
            "u",
            vec![id, Column::new("v", DataType::Int)],
        ))
        .unwrap();
        let cols = vec![0usize];

        s.insert("u", vec![vec![int(1), int(10)]]).unwrap();
        let ts1 = s.current_ts();
        s.register_snapshot(ts1);

        s.insert("u", vec![vec![int(2), int(20)]]).unwrap();
        s.update("u", &[(1, vec![(1, int(99))])]).unwrap();

        // the old snapshot still sees the original row, not the new insert
        let old = s.scan_at("u", ts1).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].values[1], int(10));
        assert_eq!(s.lookup_unique_at("u", &cols, &[int(1)], ts1), Some(1));
        assert_eq!(s.lookup_unique_at("u", &cols, &[int(2)], ts1), None);
        assert_eq!(s.lookup_range_at("u", 0, None, None, ts1).unwrap(), vec![1]);

        // latest sees both rows and the updated value
        let latest = s.scan("u").unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].values[1], int(99));
        assert_eq!(s.lookup_unique("u", &cols, &[int(2)]), Some(2));
        assert_eq!(
            s.lookup_range("u", 0, None, None).unwrap(),
            vec![1, 2]
        );

        // GC keeps the version visible to the active snapshot
        s.gc();
        assert_eq!(s.scan_at("u", ts1).unwrap()[0].values[1], int(10));
        assert_eq!(s.lookup_unique_at("u", &cols, &[int(1)], ts1), Some(1));

        // after release, old versions are pruned
        s.unregister_snapshot(ts1);
        assert_eq!(s.scan("u").unwrap()[0].values[1], int(99));
    }

    #[test]
    fn update_checked_rejects_stale_snapshot() {
        let mut s = State::new();
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        s.create_table(TableSchema::new(
            "ctr",
            vec![id, Column::new("n", DataType::Int)],
        ))
        .unwrap();
        s.insert("ctr", vec![vec![int(1), int(0)]]).unwrap();
        let snap = s.current_ts();
        // another writer commits an update after snap was taken
        s.update("ctr", &[(1, vec![(1, int(1))])]).unwrap();
        // a stale writer must be rejected with 1213
        let err = s
            .update_checked("ctr", &[(1, vec![(1, int(1))])], snap)
            .unwrap_err();
        assert_eq!(err.code, 1213);
        // a fresh snapshot succeeds
        let snap2 = s.current_ts();
        assert_eq!(
            s.update_checked("ctr", &[(1, vec![(1, int(2))])], snap2)
                .unwrap(),
            1
        );
    }

    #[test]
    fn duplicate_keys_are_rejected() {
        let mut s = State::new();
        let mut id = Column::new("id", DataType::Int);
        id.primary_key = true;
        s.create_table(TableSchema::new("u", vec![id])).unwrap();
        s.insert("u", vec![vec![int(1)]]).unwrap();
        assert_eq!(s.insert("u", vec![vec![int(1)]]).unwrap_err().code, 1062);
        assert_eq!(
            s.update("u", &[(1, vec![(0, int(1))])]).unwrap(),
            1,
            "self-assignment is not a conflict"
        );
    }
}
