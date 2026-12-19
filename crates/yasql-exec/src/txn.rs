//! Session-scoped transactions.
//!
//! A transaction materialises the tables it touches into an in-memory `State`
//! (the same transitions the engines use) and mutates only that copy. Nothing
//! reaches storage until `COMMIT`, so other connections never see uncommitted
//! rows; `ROLLBACK` simply drops the copy, which makes "rolled back == exactly
//! what it was before" true by construction.
//!
//! `COMMIT` diffs the copy against the snapshot taken when the table was first
//! touched and submits one [`TableCommit`] per table through
//! [`Storage::apply_txn`], which validates every unique key before writing.

use std::collections::{BTreeMap, BTreeSet};

use yasql_storage_api::state::State;
use yasql_storage_api::{
    table_not_found, GapBound, InsertOutcome, KeyPart, RoutineDef, RowId, Storage, StoredRow,
    TableCommit, TableSchema, TriggerDef, UserDef, ViewDef,
};
use yasql_core::types::{IsolationLevel, SqlResult, Value};
use yasql_storage_api::DbLockMode;

pub fn txn_key(name: &str) -> String {
    name.to_ascii_lowercase()
}

#[derive(Debug, Clone, Default)]
pub struct Txn {
    /// Commit timestamp the transaction's write/current-read state uses;
    /// versions newer than this are invisible to it.
    snapshot_ts: u64,
    /// Stable id of the registered read view for the write/current state.
    read_view_id: u64,
    /// Snapshot timestamp for plain consistent SELECTs under RR/SERIALIZABLE.
    consistent_ts: u64,
    /// Stable id of the pinned consistent-read view (distinct from the write view).
    consistent_view_id: u64,
    /// Whether current-read DML must preserve the original consistent snapshot.
    preserve_consistent: bool,
    state: State,
    /// Rows as they were when the table was first touched.
    base: BTreeMap<String, BTreeMap<RowId, Vec<Value>>>,
    created: BTreeSet<String>,
    dropped: BTreeSet<String>,
    touched: Vec<String>,
}

impl Txn {
    pub fn new() -> Txn {
        Txn::default()
    }

    pub fn with_snapshot(snapshot_ts: u64) -> Txn {
        Txn {
            snapshot_ts,
            consistent_ts: snapshot_ts,
            preserve_consistent: true,
            ..Txn::default()
        }
    }

    pub fn with_read_view(snapshot_ts: u64, read_view_id: u64) -> Txn {
        Txn {
            snapshot_ts,
            read_view_id,
            consistent_ts: snapshot_ts,
            preserve_consistent: true,
            ..Txn::default()
        }
    }

    pub fn with_views(
        snapshot_ts: u64,
        read_view_id: u64,
        consistent_ts: u64,
        consistent_view_id: u64,
    ) -> Txn {
        Txn {
            snapshot_ts,
            read_view_id,
            consistent_ts,
            consistent_view_id,
            ..Txn::default()
        }
    }

    pub fn snapshot_ts(&self) -> u64 {
        self.snapshot_ts
    }

    pub fn read_view_id(&self) -> u64 {
        self.read_view_id
    }

    pub fn consistent_snapshot_ts(&self) -> u64 {
        self.consistent_ts
    }

    pub fn consistent_view_id(&self) -> u64 {
        self.consistent_view_id
    }

    pub fn preserve_consistent(&self) -> bool {
        self.preserve_consistent
    }

    pub fn set_preserve_consistent(&mut self, preserve: bool) {
        self.preserve_consistent = preserve;
    }

    pub fn set_read_view(&mut self, snapshot_ts: u64, read_view_id: u64) {
        self.snapshot_ts = snapshot_ts;
        self.read_view_id = read_view_id;
    }

    /// Close both read views owned by this transaction. Safely falls back to
    /// timestamp-keyed registration for direct unit-test transactions.
    pub fn close_views(&self, storage: &dyn Storage) {
        let w = self.read_view_id;
        let c = self.consistent_view_id;
        if w != 0 {
            storage.close_read_view(w);
        } else if c == 0 && self.snapshot_ts == self.consistent_ts {
            storage.unregister_snapshot(self.snapshot_ts);
        }
        if c != 0 && c != w {
            storage.close_read_view(c);
        } else if w == 0 && c == 0 && self.snapshot_ts != self.consistent_ts {
            storage.unregister_snapshot(self.consistent_ts);
        }
    }

    /// Advance the write/current-read snapshot. When `preserve_consistent` is
    /// set (RR/SERIALIZABLE), the original consistent read view/snapshot stays
    /// pinned; otherwise (RC/RU) both snapshots advance to `new_ts`.
    pub fn rebase_write_snapshot(&mut self, storage: &dyn Storage, new_ts: u64) -> SqlResult<()> {
        if new_ts <= self.snapshot_ts {
            return Ok(());
        }
        let old_write_view = self.read_view_id;
        let old_consistent_view = self.consistent_view_id;
        let old_consistent_ts = self.consistent_ts;
        if self.preserve_consistent {
            // Real sessions already own a distinct consistent view; direct
            // callers may only have one view, so pin the old snapshot before
            // replacing the write view.
            if self.consistent_view_id == 0 && self.consistent_ts < new_ts {
                self.consistent_view_id = storage.open_read_view(self.consistent_ts);
            }
            let new_write = storage.open_read_view(new_ts);
            if let Err(e) = self.rebase_read_committed(storage, new_ts) {
                storage.close_read_view(new_write);
                return Err(e);
            }
            self.read_view_id = new_write;
            if old_write_view != 0 {
                storage.close_read_view(old_write_view);
            }
        } else {
            let new_write = storage.open_read_view(new_ts);
            let new_consistent = storage.open_read_view(new_ts);
            if let Err(e) = self.rebase_read_committed(storage, new_ts) {
                storage.close_read_view(new_write);
                storage.close_read_view(new_consistent);
                return Err(e);
            }
            self.read_view_id = new_write;
            self.consistent_view_id = new_consistent;
            self.consistent_ts = new_ts;
            if old_write_view != 0 {
                storage.close_read_view(old_write_view);
            }
            if old_consistent_view != 0 && old_consistent_view != old_write_view {
                storage.close_read_view(old_consistent_view);
            }
            let _ = old_consistent_ts;
        }
        Ok(())
    }

    /// Clone this transaction with fresh read views (for SAVEPOINT snapshot
    /// ownership so rollback/commit cannot double-close shared views).
    pub fn clone_for_savepoint(&self, storage: &dyn Storage) -> Txn {
        let mut sp = self.clone();
        sp.read_view_id = storage.open_read_view(sp.snapshot_ts);
        sp.consistent_view_id = storage.open_read_view(sp.consistent_ts);
        sp
    }

    /// Build a read-only transaction at the consistent snapshot plus all of
    /// this transaction's uncommitted local changes (used for plain SELECT
    /// after a current-read DML advanced the write snapshot).
    pub fn consistent_clone(&self, storage: &dyn Storage, view_id: u64) -> SqlResult<Txn> {
        let mut out = Txn::with_views(self.consistent_ts, view_id, self.consistent_ts, 0);
        out.preserve_consistent = true;
        for commit in self.commits()? {
            let name = commit.schema.name.clone();
            if commit.drop {
                let _ = out.touch(storage, &name);
                if out.state.has_table(&name) {
                    let _ = out.drop_table(&name);
                }
                continue;
            }
            if commit.create {
                out.create_table(commit.schema.clone())?;
            } else {
                out.touch(storage, &name)?;
            }
            if !commit.delete.is_empty() {
                let _ = out.delete(&name, &commit.delete);
            }
            for (id, patch) in &commit.update {
                let _ = out.update(&name, &[(*id, patch.clone())]);
            }
            if !commit.insert.is_empty() {
                let rows: Vec<Vec<Value>> = commit.insert.iter().map(|(_, v)| v.clone()).collect();
                out.insert(&name, rows)?;
            }
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.touched.is_empty() && self.created.is_empty()
    }

    pub fn is_dropped(&self, name: &str) -> bool {
        self.dropped.contains(&txn_key(name))
    }

    pub fn was_created(&self, name: &str) -> bool {
        self.created.contains(&txn_key(name))
    }

    /// Materialise a table so reads and writes inside the transaction see a
    /// consistent copy of it.
    pub fn touch(&mut self, storage: &dyn Storage, name: &str) -> SqlResult<()> {
        let k = txn_key(name);
        if self.dropped.contains(&k) {
            return Err(table_not_found("yasql", name));
        }
        if self.state.has_table(&k) {
            return Ok(());
        }
        self.load(storage, name)
    }

    fn load(&mut self, storage: &dyn Storage, name: &str) -> SqlResult<()> {
        let k = txn_key(name);
        let schema = storage
            .schema(name)
            .ok_or_else(|| table_not_found("yasql", name))?;
        let saved_dirty = yasql_storage_api::dirty_view_conn();
        yasql_storage_api::set_dirty_view_conn(None);
        let rows_result = storage.scan_at(name, self.snapshot_ts);
        yasql_storage_api::set_dirty_view_conn(saved_dirty);
        let rows = rows_result?;
        let _ = self.state.drop_table(&k);
        self.state.create_table(schema)?;
        let with_ids: Vec<(RowId, Vec<Value>)> =
            rows.into_iter().map(|r| (r.id, r.values)).collect();
        self.base
            .insert(k.clone(), with_ids.iter().cloned().collect());
        self.state.insert_with_ids_unchecked(&k, with_ids)?;
        // Deleted rows may have been the highest auto-increment ids, so copy
        // the live counter instead of reconstructing it from visible rows.
        if let Some(next_auto) = storage.auto_counter(name) {
            self.state.set_auto_after(&k, next_auto, 0)?;
        }
        if !self.touched.contains(&k) {
            self.touched.push(k);
        }
        Ok(())
    }

    /// Refresh the transaction's read view to `new_snapshot` (READ COMMITTED /
    /// READ UNCOMMITTED), preserving local uncommitted writes.
    pub fn rebase_read_committed(
        &mut self,
        storage: &dyn Storage,
        new_snapshot: u64,
    ) -> SqlResult<()> {
        if new_snapshot <= self.snapshot_ts {
            return Ok(());
        }
        let touched = self.touched.clone();
        for name in touched {
            let k = txn_key(&name);
            if self.created.contains(&k) || self.dropped.contains(&k) {
                continue;
            }
            let Some(schema) = storage.schema(&name) else {
                continue;
            };
            let latest_rows = storage.scan_at(&name, new_snapshot)?;
            // `committed` is the new baseline for this write snapshot; `merged`
            // additionally keeps the transaction's local (uncommitted) diffs
            // against the old baseline so COMMIT can still emit them.
            let committed: BTreeMap<RowId, Vec<Value>> = latest_rows
                .into_iter()
                .map(|r| (r.id, r.values))
                .collect();
            let mut merged = committed.clone();
            let base = self.base.get(&k).cloned().unwrap_or_default();
            let current: BTreeMap<RowId, Vec<Value>> = self
                .state
                .scan(&name)?
                .into_iter()
                .map(|r| (r.id, r.values))
                .collect();
            let mut local_updates: Vec<(RowId, Vec<Value>)> = Vec::new();
            let mut local_inserts: Vec<Vec<Value>> = Vec::new();
            for (rid, vals) in &current {
                match base.get(rid) {
                    None => local_inserts.push(vals.clone()),
                    Some(old) if old != vals => local_updates.push((*rid, vals.clone())),
                    _ => {}
                }
            }
            for rid in base.keys() {
                if !current.contains_key(rid) {
                    merged.remove(rid);
                }
            }
            for (rid, vals) in local_updates {
                if merged.contains_key(&rid) {
                    merged.insert(rid, vals);
                } else {
                    let nid = merged.keys().next_back().copied().unwrap_or(0) + 1;
                    merged.insert(nid, vals);
                }
            }
            for vals in local_inserts {
                let nid = merged.keys().next_back().copied().unwrap_or(0) + 1;
                merged.insert(nid, vals);
            }
            let rows: Vec<(RowId, Vec<Value>)> = merged.into_iter().collect();
            self.state.drop_table(&name)?;
            self.state.create_table(schema)?;
            self.base.insert(k.clone(), committed);
            self.state.insert_with_ids_unchecked(&name, rows)?;
        }
        self.snapshot_ts = new_snapshot;
        Ok(())
    }

    pub fn schema(&self, name: &str) -> Option<TableSchema> {
        let k = txn_key(name);
        if self.dropped.contains(&k) {
            return None;
        }
        self.state.schema(&k)
    }

    pub fn list_tables(&self) -> Vec<TableSchema> {
        self.state
            .list_tables()
            .into_iter()
            .filter(|t| !self.dropped.contains(&txn_key(&t.name)))
            .collect()
    }

    pub fn scan(&self, name: &str) -> SqlResult<Vec<StoredRow>> {
        self.state.scan(name)
    }

    pub fn create_table(&mut self, schema: TableSchema) -> SqlResult<()> {
        let k = txn_key(&schema.name);
        self.dropped.remove(&k);
        self.state.create_table(schema)?;
        self.created.insert(k.clone());
        if !self.touched.contains(&k) {
            self.touched.push(k);
        }
        Ok(())
    }

    pub fn drop_table(&mut self, name: &str) -> SqlResult<()> {
        let k = txn_key(name);
        let existed_in_txn = self.state.has_table(&k);
        if !existed_in_txn && !self.created.contains(&k) {
            // not touched yet: verify it exists before recording the drop
            return Err(table_not_found("yasql", name));
        }
        if existed_in_txn {
            self.state.drop_table(&k)?;
        }
        self.created.remove(&k);
        self.base.remove(&k);
        self.dropped.insert(k.clone());
        if !self.touched.contains(&k) {
            self.touched.push(k);
        }
        Ok(())
    }

    pub fn truncate(&mut self, name: &str) -> SqlResult<()> {
        self.state.truncate(name)
    }

    pub fn insert(&mut self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        self.state.insert(table, rows)
    }

    pub fn update(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
    ) -> SqlResult<u64> {
        self.state.update(table, changes)
    }

    pub fn delete(&mut self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        self.state.delete(table, ids)
    }

    pub fn allocate_auto_ids(&mut self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        self.state.allocate_auto_ids(table, count)
    }

    pub fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> Option<RowId> {
        self.state.lookup_unique(table, cols, key)
    }

    pub fn row_by_id(&self, table: &str, id: RowId) -> Option<StoredRow> {
        self.state.row_by_id(table, id)
    }
    pub fn lookup_index_eq(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
    ) -> Option<Vec<RowId>> {
        self.state
            .lookup_index_eq_at(table, cols, values, self.state.current_ts())
    }

    pub fn lookup_index_range(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> Option<Vec<RowId>> {
        self.state.lookup_index_range_at(
            table,
            cols,
            prefix_values,
            lo,
            hi,
            self.state.current_ts(),
        )
    }

    pub fn index_entries(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        desc: bool,
    ) -> Option<Vec<(RowId, Vec<Value>)>> {
        self.state.index_entries_at(
            table,
            cols,
            prefix_values,
            lo,
            hi,
            self.state.current_ts(),
            desc,
        )
    }

    pub fn table_row_count(&self, table: &str) -> u64 {
        self.state.table_row_count(table)
    }

    pub fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> Option<Vec<RowId>> {
        self.state.lookup_range(table, col, lo, hi)
    }

    pub fn stats(&self) -> Vec<(String, u64)> {
        let (tables, rows, bytes) = self.state.row_counts();
        vec![
            ("tables".to_string(), tables),
            ("rows".to_string(), rows),
            ("bytes".to_string(), bytes),
        ]
    }

    /// Diff every touched table against its snapshot.
    pub fn commits(&self) -> SqlResult<Vec<TableCommit>> {
        let mut out = Vec::new();
        for k in &self.touched {
            if self.dropped.contains(k) {
                out.push(TableCommit {
                    schema: TableSchema::new(k, Vec::new()),
                    create: false,
                    drop: true,
                    insert: Vec::new(),
                    update: Vec::new(),
                    delete: Vec::new(),
                });
                continue;
            }
            let schema = match self.state.schema(k) {
                Some(s) => s,
                None => continue,
            };
            let mut commit = TableCommit {
                schema,
                create: self.created.contains(k),
                drop: false,
                insert: Vec::new(),
                update: Vec::new(),
                delete: Vec::new(),
            };
            let rows = self.state.scan(k)?;

            if commit.create {
                commit.insert = rows.into_iter().map(|r| (r.id, r.values)).collect();
            } else {
                let empty = BTreeMap::new();
                let base = self.base.get(k).unwrap_or(&empty);
                for row in &rows {
                    match base.get(&row.id) {
                        None => commit.insert.push((row.id, row.values.clone())),
                        Some(old) if old != &row.values => {
                            let patch: Vec<(usize, Value)> = row
                                .values
                                .iter()
                                .enumerate()
                                .filter(|(i, v)| old.get(*i) != Some(*v))
                                .map(|(i, v)| (i, v.clone()))
                                .collect();
                            if !patch.is_empty() {
                                commit.update.push((row.id, patch));
                            }
                        }
                        Some(_) => {}
                    }
                }
                let present: BTreeSet<RowId> = rows.iter().map(|r| r.id).collect();
                for id in base.keys() {
                    if !present.contains(id) {
                        commit.delete.push(*id);
                    }
                }
            }

            if !commit.is_empty() {
                out.push(commit);
            }
        }
        Ok(out)
    }

    pub fn rollback(self) {
        // dropping the copy is the rollback: nothing was ever written
    }
}

// ---------------------------------------------------------------------------
// access abstraction: the executor talks to either a transaction or storage
// ---------------------------------------------------------------------------

pub trait TableAccess {
    fn schema(&self, table: &str) -> Option<TableSchema>;
    fn schema_arc(&self, table: &str) -> Option<std::sync::Arc<TableSchema>> {
        self.schema(table).map(std::sync::Arc::new)
    }
    fn list_tables(&self) -> Vec<TableSchema>;
    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>>;
    /// Scan returning only rows accepted by `pred`. Storage-backed access
    /// evaluates the predicate without cloning rejected rows.
    fn scan_filtered(
        &self,
        table: &str,
        pred: &mut dyn FnMut(&[Value]) -> bool,
    ) -> SqlResult<Vec<StoredRow>> {
        let rows = self.scan(table)?;
        Ok(rows.into_iter().filter(|r| pred(&r.values)).collect())
    }
    fn touch(&mut self, table: &str) -> SqlResult<()>;
    fn create_table(&mut self, schema: TableSchema) -> SqlResult<()>;
    fn alter_table(&mut self, schema: TableSchema) -> SqlResult<()>;
    fn drop_table(&mut self, table: &str) -> SqlResult<()>;
    fn truncate(&mut self, table: &str) -> SqlResult<()>;
    fn insert(&mut self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome>;
    /// Insert rows with auto-increment assignment. The default reserves ids
    /// then inserts; storage-backed access overrides it to commit once.
    fn insert_auto(
        &mut self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
    ) -> SqlResult<InsertOutcome> {
        let mut rows = rows;
        let mut auto_ids = Vec::with_capacity(rows.len());
        let mut row_ids = Vec::new();
        for mut r in rows.drain(..) {
            if yasql_storage_api::needs_auto_value(r.get(auto_col)) {
                let id = self.allocate_auto_ids(table, 1)?.into_iter().next().unwrap_or(1);
                if let Some(slot) = r.get_mut(auto_col) {
                    *slot = Value::Int(id);
                }
            }
            let val = r.get(auto_col).and_then(yasql_storage_api::value_i64).unwrap_or(0);
            auto_ids.push(val);
            let mut out = self.insert(table, vec![r])?;
            row_ids.append(&mut out.row_ids);
        }
        Ok(InsertOutcome { row_ids, auto_ids })
    }
    fn update(&mut self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64>;
    fn delete(&mut self, table: &str, ids: &[RowId]) -> SqlResult<u64>;
    fn allocate_auto_ids(&mut self, table: &str, count: usize) -> SqlResult<Vec<i64>>;
    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>>;
    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>>;
    fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>>;
    fn lookup_index_eq(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
    ) -> SqlResult<Option<Vec<RowId>>> {
        let _ = (table, cols, values);
        Ok(None)
    }
    fn lookup_index_range(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let _ = (table, cols, prefix_values, lo, hi);
        Ok(None)
    }
    #[allow(clippy::type_complexity)]
    fn index_entries(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        desc: bool,
    ) -> SqlResult<Option<Vec<(RowId, Vec<Value>)>>> {
        let _ = (table, cols, prefix_values, lo, hi, desc);
        Ok(None)
    }
    #[allow(clippy::too_many_arguments)]
    fn index_eq_topk_by_col(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        order_col: usize,
        desc: bool,
        limit: usize,
    ) -> SqlResult<Option<Vec<StoredRow>>> {
        let _ = (table, cols, values, order_col, desc, limit);
        Ok(None)
    }
    fn table_row_count(&self, table: &str) -> u64 {
        let _ = table;
        0
    }
    fn stats(&self) -> Vec<(String, u64)>;
    fn databases(&self) -> Vec<String>;

    // -- locking / isolation ------------------------------------------------
    fn global_isolation(&self) -> IsolationLevel {
        IsolationLevel::RepeatableRead
    }
    fn set_global_isolation(&mut self, level: IsolationLevel) -> SqlResult<()> {
        let _ = level;
        Ok(())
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
    /// True when the access might currently have persistent locks to respect.
    fn locks_active(&self) -> bool {
        true
    }
    fn is_transactional(&self) -> bool {
        false
    }
    fn refresh_read_view(&mut self) -> SqlResult<()> {
        Ok(())
    }

    // -- databases / users --------------------------------------------------
    fn create_database(&mut self, name: &str, if_not_exists: bool) -> SqlResult<()>;
    fn create_database_charset(
        &mut self,
        name: &str,
        if_not_exists: bool,
        charset: &str,
        collation: &str,
    ) -> SqlResult<()> {
        let _ = (charset, collation);
        self.create_database(name, if_not_exists)
    }
    fn database_charset(&self, name: &str) -> (String, String);
    fn drop_database(&mut self, name: &str, if_exists: bool) -> SqlResult<()>;
    fn list_databases(&self) -> Vec<String>;
    fn database_exists(&self, name: &str) -> bool;
    fn create_user(&mut self, user: UserDef) -> SqlResult<()>;
    fn drop_user(&mut self, name: &str) -> SqlResult<()>;
    fn get_user(&self, name: &str) -> Option<UserDef>;
    fn list_users(&self) -> Vec<UserDef>;
    fn replace_user(&mut self, user: UserDef) -> SqlResult<()>;

    // -- views / triggers / routines ---------------------------------------
    fn view(&self, table: &str) -> Option<ViewDef>;
    fn create_view(&mut self, def: ViewDef) -> SqlResult<()>;
    fn replace_view(&mut self, def: ViewDef) -> SqlResult<()>;
    fn drop_view(&mut self, name: &str) -> SqlResult<()>;
    fn list_views(&self) -> Vec<ViewDef>;
    fn all_views(&self) -> Vec<ViewDef> {
        self.list_views()
    }
    fn has_views(&self) -> bool {
        true
    }
    fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef>;
    fn has_triggers(&self, table: &str) -> bool {
        !self.triggers_for_table(table).is_empty()
    }
    fn has_fk_involvement(&self, table: &str) -> bool {
        let _ = table;
        false
    }
    fn all_tables(&self) -> Vec<TableSchema> {
        self.list_tables()
    }
    fn list_triggers(&self) -> Vec<TriggerDef>;
    fn all_triggers(&self) -> Vec<TriggerDef> {
        self.list_triggers()
    }
    fn create_trigger(&mut self, def: TriggerDef) -> SqlResult<()>;
    fn drop_trigger(&mut self, name: &str) -> SqlResult<()>;
    fn routine(&self, name: &str, kind: &str) -> Option<RoutineDef>;
    fn list_routines(&self) -> Vec<RoutineDef>;
    fn all_routines(&self) -> Vec<RoutineDef> {
        self.list_routines()
    }
    fn create_routine(&mut self, def: RoutineDef) -> SqlResult<()>;
    fn drop_routine(&mut self, name: &str, kind: &str) -> SqlResult<()>;

    // -- optimistic single-statement snapshot path -------------------------
    /// Latest committed timestamp (0 when the access has its own fixed
    /// snapshot or does not track versions).
    fn current_ts(&self) -> u64 {
        0
    }
    fn scan_at(&self, table: &str, snapshot: u64) -> SqlResult<Vec<StoredRow>> {
        let _ = snapshot;
        self.scan(table)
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
    fn lookup_unique_row(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
    ) -> SqlResult<Option<StoredRow>> {
        match self.lookup_unique(table, cols, key)? {
            Some(id) => self.get_row(table, id),
            None => Ok(None),
        }
    }
    /// Pin a fresh snapshot timestamp for the duration of a statement.
    fn pin_snapshot(&mut self) -> u64 {
        0
    }
    fn unpin_snapshot(&mut self, ts: u64) {
        let _ = ts;
    }
    /// Apply an update computed from the state at `snapshot`; storage-backed
    /// access rejects with 1213 when a target row changed since then.
    fn update_at(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        snapshot: u64,
    ) -> SqlResult<u64> {
        let _ = snapshot;
        self.update(table, changes)
    }
    fn increment_by_unique(
        &mut self,
        table: &str,
        key_cols: &[usize],
        key_values: &[Value],
        increments: &[(usize, i64)],
    ) -> SqlResult<Option<u64>> {
        let _ = (table, key_cols, key_values, increments);
        Ok(None)
    }
}

pub struct StoreAccess<'a> {
    pub storage: &'a dyn Storage,
    /// Namespace (database) used to qualify unqualified table names.
    pub db: String,
}

impl StoreAccess<'_> {
    fn qual(&self, table: &str) -> String {
        if table.contains('.') {
            table.to_string()
        } else {
            format!("{}.{}", self.db, table)
        }
    }

    fn logical(name: &str) -> String {
        match name.split_once('.') {
            Some((_, table)) => table.to_string(),
            None => name.to_string(),
        }
    }
}

impl TableAccess for StoreAccess<'_> {
    fn schema(&self, table: &str) -> Option<TableSchema> {
        self.storage.schema(&self.qual(table)).map(|mut s| {
            s.name = Self::logical(&s.name);
            s
        })
    }
    fn schema_arc(&self, table: &str) -> Option<std::sync::Arc<TableSchema>> {
        self.storage.schema_arc(&self.qual(table))
    }

    fn list_tables(&self) -> Vec<TableSchema> {
        let prefix = format!("{}.", self.db);
        self.storage
            .list_tables()
            .into_iter()
            .filter_map(|mut t| {
                let rest = t.name.strip_prefix(&prefix)?.to_string();
                t.name = rest;
                Some(t)
            })
            .collect()
    }

    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        self.storage.scan(&self.qual(table))
    }

    fn scan_filtered(
        &self,
        table: &str,
        pred: &mut dyn FnMut(&[Value]) -> bool,
    ) -> SqlResult<Vec<StoredRow>> {
        let snap = self.storage.current_ts();
        self.storage
            .scan_filtered_at(&self.qual(table), snap, pred)
    }

    fn touch(&mut self, _table: &str) -> SqlResult<()> {
        // Stored-backed access reads live storage on every call, so there is
        // no transaction copy to load; the following operation reports a
        // missing table with the right error.
        Ok(())
    }

    fn create_table(&mut self, mut schema: TableSchema) -> SqlResult<()> {
        schema.name = self.qual(&schema.name);
        self.storage.create_table(schema)
    }

    fn alter_table(&mut self, mut schema: TableSchema) -> SqlResult<()> {
        schema.name = self.qual(&schema.name);
        self.storage.alter_table(schema)
    }

    fn create_database(&mut self, name: &str, if_not_exists: bool) -> SqlResult<()> {
        self.storage.create_database(name, if_not_exists)
    }

    fn create_database_charset(
        &mut self,
        name: &str,
        if_not_exists: bool,
        charset: &str,
        collation: &str,
    ) -> SqlResult<()> {
        self.storage
            .create_database_charset(name, if_not_exists, charset, collation)
    }

    fn database_charset(&self, name: &str) -> (String, String) {
        self.storage.database_charset(name).unwrap_or_else(|| {
            ("utf8mb4".to_string(), "utf8mb4_0900_bin".to_string())
        })
    }

    fn drop_database(&mut self, name: &str, if_exists: bool) -> SqlResult<()> {
        self.storage.drop_database(name, if_exists)
    }

    fn list_databases(&self) -> Vec<String> {
        self.storage.list_databases()
    }

    fn database_exists(&self, name: &str) -> bool {
        self.storage.database_exists(name)
    }

    fn create_user(&mut self, user: UserDef) -> SqlResult<()> {
        self.storage.create_user(user)
    }

    fn drop_user(&mut self, name: &str) -> SqlResult<()> {
        self.storage.drop_user(name)
    }

    fn get_user(&self, name: &str) -> Option<UserDef> {
        self.storage.get_user(name)
    }

    fn list_users(&self) -> Vec<UserDef> {
        self.storage.list_users()
    }

    fn replace_user(&mut self, user: UserDef) -> SqlResult<()> {
        self.storage.replace_user(user)
    }

    fn global_isolation(&self) -> IsolationLevel {
        self.storage.global_isolation()
    }

    fn set_global_isolation(&mut self, level: IsolationLevel) -> SqlResult<()> {
        self.storage.set_global_isolation(level)
    }

    fn lock_table(
        &self,
        conn_id: u32,
        table: &str,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .lock_table(conn_id, &self.qual(table), mode, wait_ms)
    }

    fn lock_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .lock_row(conn_id, &self.qual(table), row, mode, wait_ms)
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
        self.storage
            .lock_gap(conn_id, &self.qual(table), column, lo, hi, mode, wait_ms)
    }

    fn lock_insert_intention(
        &self,
        conn_id: u32,
        table: &str,
        column: &str,
        value: &KeyPart,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .lock_insert_intention(conn_id, &self.qual(table), column, value, wait_ms)
    }

    fn lock_checkpoint(&self, conn_id: u32) -> u64 {
        self.storage.lock_checkpoint(conn_id)
    }

    fn rollback_locks_to(&self, conn_id: u32, checkpoint: u64) {
        self.storage.rollback_locks_to(conn_id, checkpoint);
    }

    fn release_locks(&self, conn_id: u32) {
        self.storage.release_locks(conn_id);
    }
    fn locks_active(&self) -> bool {
        self.storage.has_active_locks()
    }

    fn probe_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .probe_row(conn_id, &self.qual(table), row, mode, wait_ms)
    }
    fn drop_table(&mut self, table: &str) -> SqlResult<()> {
        self.storage.drop_table(&self.qual(table))
    }

    fn truncate(&mut self, table: &str) -> SqlResult<()> {
        self.storage.truncate(&self.qual(table))
    }

    fn insert(&mut self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        self.storage.insert(&self.qual(table), rows)
    }

    fn insert_auto(
        &mut self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
    ) -> SqlResult<InsertOutcome> {
        self.storage.insert_auto(&self.qual(table), rows, auto_col)
    }

    fn update(&mut self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64> {
        self.storage.update(&self.qual(table), changes)
    }

    fn delete(&mut self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        self.storage.delete(&self.qual(table), ids)
    }

    fn allocate_auto_ids(&mut self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        self.storage.allocate_auto_ids(&self.qual(table), count)
    }

    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>> {
        self.storage.lookup_unique(&self.qual(table), cols, key)
    }

    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>> {
        self.storage.get_row(&self.qual(table), id)
    }

    fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        self.storage.lookup_range(&self.qual(table), col, lo, hi)
    }

    fn lookup_index_eq(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ts = self.storage.current_ts();
        self.storage
            .lookup_index_eq_at(&self.qual(table), cols, values, ts)
    }

    fn lookup_index_range(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ts = self.storage.current_ts();
        self.storage.lookup_index_range_at(
            &self.qual(table),
            cols,
            prefix_values,
            lo,
            hi,
            ts,
        )
    }

    fn index_entries(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        desc: bool,
    ) -> SqlResult<Option<Vec<(RowId, Vec<Value>)>>> {
        let ts = self.storage.current_ts();
        Ok(self.storage.index_entries_at(
            &self.qual(table),
            cols,
            prefix_values,
            lo,
            hi,
            ts,
            desc,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn index_eq_topk_by_col(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        order_col: usize,
        desc: bool,
        limit: usize,
    ) -> SqlResult<Option<Vec<StoredRow>>> {
        let ts = self.storage.current_ts();
        Ok(self.storage.index_eq_topk_by_col_at(
            &self.qual(table),
            cols,
            values,
            ts,
            order_col,
            desc,
            limit,
        ))
    }

    fn table_row_count(&self, table: &str) -> u64 {
        self.storage.table_row_count(&self.qual(table))
    }

    fn stats(&self) -> Vec<(String, u64)> {
        self.storage.stats()
    }

    fn current_ts(&self) -> u64 {
        self.storage.current_ts()
    }

    fn scan_at(&self, table: &str, snapshot: u64) -> SqlResult<Vec<StoredRow>> {
        self.storage.scan_at(&self.qual(table), snapshot)
    }

    fn lookup_unique_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<RowId>> {
        self.storage
            .lookup_unique_at(&self.qual(table), cols, key, snapshot)
    }

    fn get_row_at(&self, table: &str, id: RowId, snapshot: u64) -> SqlResult<Option<StoredRow>> {
        self.storage.get_row_at(&self.qual(table), id, snapshot)
    }
    fn lookup_unique_row(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
    ) -> SqlResult<Option<StoredRow>> {
        let ts = self.storage.current_ts();
        self.storage
            .unique_row_at(&self.qual(table), cols, key, ts)
    }

    fn pin_snapshot(&mut self) -> u64 {
        self.storage.pin_snapshot()
    }

    fn unpin_snapshot(&mut self, ts: u64) {
        self.storage.unpin_snapshot(ts);
    }

    fn update_at(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        snapshot: u64,
    ) -> SqlResult<u64> {
        self.storage
            .update_checked(&self.qual(table), changes, snapshot)
    }

    fn increment_by_unique(
        &mut self,
        table: &str,
        key_cols: &[usize],
        key_values: &[Value],
        increments: &[(usize, i64)],
    ) -> SqlResult<Option<u64>> {
        self.storage.increment_by_unique(
            &self.qual(table),
            key_cols,
            key_values,
            increments,
        )
    }

    fn databases(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .storage
            .list_tables()
            .into_iter()
            .filter_map(|t| t.name.split_once('.').map(|(db, _)| db.to_string()))
            .collect();
        out.push(self.db.clone());
        out.sort();
        out.dedup();
        out
    }

    fn view(&self, table: &str) -> Option<ViewDef> {
        self.storage.get_view(&self.qual(table)).map(|mut v| {
            v.name = Self::logical(&v.name);
            v
        })
    }

    fn create_view(&mut self, mut def: ViewDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        self.storage.create_view(def)
    }

    fn replace_view(&mut self, mut def: ViewDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        self.storage.replace_view(def)
    }

    fn drop_view(&mut self, name: &str) -> SqlResult<()> {
        self.storage.drop_view(&self.qual(name))
    }

    fn list_views(&self) -> Vec<ViewDef> {
        let prefix = format!("{}.", self.db);
        self.storage
            .list_views()
            .into_iter()
            .filter_map(|mut v| {
                v.name = v.name.strip_prefix(&prefix)?.to_string();
                Some(v)
            })
            .collect()
    }

    fn all_views(&self) -> Vec<ViewDef> {
        self.storage.list_views()
    }
    fn has_views(&self) -> bool {
        self.storage.has_views()
    }

    fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef> {
        self.storage
            .triggers_for_table(&self.qual(table))
            .into_iter()
            .map(|mut t| {
                t.name = Self::logical(&t.name);
                t.table = Self::logical(&t.table);
                t
            })
            .collect()
    }

    fn has_triggers(&self, table: &str) -> bool {
        self.storage.has_triggers(&self.qual(table))
    }

    fn has_fk_involvement(&self, table: &str) -> bool {
        self.storage.has_fk_involvement(&self.qual(table))
    }

    fn all_tables(&self) -> Vec<TableSchema> {
        self.storage.list_tables()
    }

    fn list_triggers(&self) -> Vec<TriggerDef> {
        let prefix = format!("{}.", self.db);
        self.storage
            .list_triggers()
            .into_iter()
            .filter_map(|mut t| {
                t.name = t.name.strip_prefix(&prefix)?.to_string();
                t.table = t.table.strip_prefix(&prefix)?.to_string();
                Some(t)
            })
            .collect()
    }

    fn all_triggers(&self) -> Vec<TriggerDef> {
        self.storage.list_triggers()
    }

    fn create_trigger(&mut self, mut def: TriggerDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        def.table = self.qual(&def.table);
        self.storage.create_trigger(def)
    }

    fn drop_trigger(&mut self, name: &str) -> SqlResult<()> {
        self.storage.drop_trigger(&self.qual(name))
    }

    fn routine(&self, name: &str, kind: &str) -> Option<RoutineDef> {
        self.storage.get_routine(&self.qual(name), kind).map(|mut r| {
            r.name = Self::logical(&r.name);
            r
        })
    }

    fn list_routines(&self) -> Vec<RoutineDef> {
        let prefix = format!("{}.", self.db);
        self.storage
            .list_routines()
            .into_iter()
            .filter_map(|mut r| {
                r.name = r.name.strip_prefix(&prefix)?.to_string();
                Some(r)
            })
            .collect()
    }

    fn all_routines(&self) -> Vec<RoutineDef> {
        self.storage.list_routines()
    }

    fn create_routine(&mut self, mut def: RoutineDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        self.storage.create_routine(def)
    }

    fn drop_routine(&mut self, name: &str, kind: &str) -> SqlResult<()> {
        self.storage.drop_routine(&self.qual(name), kind)
    }
}

pub struct TxnAccess<'a> {
    pub txn: &'a mut Txn,
    pub storage: &'a dyn Storage,
    pub db: String,
}

impl TxnAccess<'_> {
    fn qual(&self, table: &str) -> String {
        if table.contains('.') {
            table.to_string()
        } else {
            format!("{}.{}", self.db, table)
        }
    }

    fn logical(name: &str) -> String {
        match name.split_once('.') {
            Some((_, table)) => table.to_string(),
            None => name.to_string(),
        }
    }
}

impl TableAccess for TxnAccess<'_> {
    fn schema(&self, table: &str) -> Option<TableSchema> {
        let qualified = self.qual(table);
        if let Some(mut schema) = self.txn.schema(&qualified) {
            schema.name = Self::logical(&schema.name);
            return Some(schema);
        }
        if self.txn.is_dropped(&qualified) || self.txn.was_created(&qualified) {
            return None;
        }
        self.storage.schema(&qualified).map(|mut s| {
            s.name = Self::logical(&s.name);
            s
        })
    }

    fn list_tables(&self) -> Vec<TableSchema> {
        let prefix = format!("{}.", self.db);
        let mut out: BTreeMap<String, TableSchema> = BTreeMap::new();
        for mut t in self.storage.list_tables() {
            if let Some(rest) = t.name.strip_prefix(&prefix) {
                let rest = rest.to_string();
                t.name = rest.clone();
                out.insert(rest, t);
            }
        }
        for mut t in self.txn.list_tables() {
            if let Some(rest) = t.name.strip_prefix(&prefix) {
                let rest = rest.to_string();
                t.name = rest.clone();
                out.insert(rest, t);
            }
        }
        out.into_values().collect()
    }

    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        let qualified = self.qual(table);
        let mut rows = self.txn.scan(&qualified)?;
        if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
            self.storage
                .apply_uncommitted_overlay(&qualified, viewer, &mut rows);
        }
        Ok(rows)
    }

    fn touch(&mut self, table: &str) -> SqlResult<()> {
        let qualified = self.qual(table);
        self.txn.touch(self.storage, &qualified)
    }

    fn create_table(&mut self, mut schema: TableSchema) -> SqlResult<()> {
        schema.name = self.qual(&schema.name);
        self.txn.create_table(schema)
    }
    fn alter_table(&mut self, mut schema: TableSchema) -> SqlResult<()> {
        schema.name = self.qual(&schema.name);
        self.storage.alter_table(schema)
    }

    fn create_database(&mut self, name: &str, if_not_exists: bool) -> SqlResult<()> {
        self.storage.create_database(name, if_not_exists)
    }

    fn create_database_charset(
        &mut self,
        name: &str,
        if_not_exists: bool,
        charset: &str,
        collation: &str,
    ) -> SqlResult<()> {
        self.storage
            .create_database_charset(name, if_not_exists, charset, collation)
    }

    fn database_charset(&self, name: &str) -> (String, String) {
        self.storage.database_charset(name).unwrap_or_else(|| {
            ("utf8mb4".to_string(), "utf8mb4_0900_bin".to_string())
        })
    }

    fn drop_database(&mut self, name: &str, if_exists: bool) -> SqlResult<()> {
        self.storage.drop_database(name, if_exists)
    }

    fn list_databases(&self) -> Vec<String> {
        self.storage.list_databases()
    }

    fn database_exists(&self, name: &str) -> bool {
        self.storage.database_exists(name)
    }

    fn create_user(&mut self, user: UserDef) -> SqlResult<()> {
        self.storage.create_user(user)
    }

    fn drop_user(&mut self, name: &str) -> SqlResult<()> {
        self.storage.drop_user(name)
    }

    fn get_user(&self, name: &str) -> Option<UserDef> {
        self.storage.get_user(name)
    }

    fn list_users(&self) -> Vec<UserDef> {
        self.storage.list_users()
    }

    fn replace_user(&mut self, user: UserDef) -> SqlResult<()> {
        self.storage.replace_user(user)
    }

    fn global_isolation(&self) -> IsolationLevel {
        self.storage.global_isolation()
    }

    fn set_global_isolation(&mut self, level: IsolationLevel) -> SqlResult<()> {
        self.storage.set_global_isolation(level)
    }

    fn lock_table(
        &self,
        conn_id: u32,
        table: &str,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .lock_table(conn_id, &self.qual(table), mode, wait_ms)
    }

    fn lock_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .lock_row(conn_id, &self.qual(table), row, mode, wait_ms)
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
        self.storage
            .lock_gap(conn_id, &self.qual(table), column, lo, hi, mode, wait_ms)
    }

    fn lock_insert_intention(
        &self,
        conn_id: u32,
        table: &str,
        column: &str,
        value: &KeyPart,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .lock_insert_intention(conn_id, &self.qual(table), column, value, wait_ms)
    }

    fn lock_checkpoint(&self, conn_id: u32) -> u64 {
        self.storage.lock_checkpoint(conn_id)
    }

    fn rollback_locks_to(&self, conn_id: u32, checkpoint: u64) {
        self.storage.rollback_locks_to(conn_id, checkpoint);
    }

    fn release_locks(&self, conn_id: u32) {
        self.storage.release_locks(conn_id);
    }

    fn probe_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.storage
            .probe_row(conn_id, &self.qual(table), row, mode, wait_ms)
    }

    fn is_transactional(&self) -> bool {
        true
    }

    fn refresh_read_view(&mut self) -> SqlResult<()> {
        let new_ts = self.storage.current_ts();
        if new_ts > self.txn.snapshot_ts() {
            let saved_dirty = yasql_storage_api::dirty_view_conn();
            yasql_storage_api::set_dirty_view_conn(None);
            let rebase_result = self.txn.rebase_write_snapshot(self.storage, new_ts);
            yasql_storage_api::set_dirty_view_conn(saved_dirty);
            rebase_result?;
        }
        Ok(())
    }
    fn index_entries(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        desc: bool,
    ) -> SqlResult<Option<Vec<(RowId, Vec<Value>)>>> {
        Ok(self.txn.index_entries(&self.qual(table), cols, prefix_values, lo, hi, desc))
    }

    fn table_row_count(&self, table: &str) -> u64 {
        self.txn.table_row_count(&self.qual(table))
    }

    fn view(&self, table: &str) -> Option<ViewDef> {
        self.storage.get_view(&self.qual(table)).map(|mut v| {
            v.name = Self::logical(&v.name);
            v
        })
    }

    fn create_view(&mut self, mut def: ViewDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        self.storage.create_view(def)
    }

    fn replace_view(&mut self, mut def: ViewDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        self.storage.replace_view(def)
    }

    fn drop_view(&mut self, name: &str) -> SqlResult<()> {
        self.storage.drop_view(&self.qual(name))
    }

    fn list_views(&self) -> Vec<ViewDef> {
        let prefix = format!("{}.", self.db);
        self.storage
            .list_views()
            .into_iter()
            .filter_map(|mut v| {
                v.name = v.name.strip_prefix(&prefix)?.to_string();
                Some(v)
            })
            .collect()
    }

    fn all_views(&self) -> Vec<ViewDef> {
        self.storage.list_views()
    }

    fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef> {
        self.storage
            .triggers_for_table(&self.qual(table))
            .into_iter()
            .map(|mut t| {
                t.name = Self::logical(&t.name);
                t.table = Self::logical(&t.table);
                t
            })
            .collect()
    }

    fn has_triggers(&self, table: &str) -> bool {
        self.storage.has_triggers(&self.qual(table))
    }

    fn has_fk_involvement(&self, table: &str) -> bool {
        self.storage.has_fk_involvement(&self.qual(table))
    }

    fn all_tables(&self) -> Vec<TableSchema> {
        self.storage.list_tables()
    }

    fn list_triggers(&self) -> Vec<TriggerDef> {
        let prefix = format!("{}.", self.db);
        self.storage
            .list_triggers()
            .into_iter()
            .filter_map(|mut t| {
                t.name = t.name.strip_prefix(&prefix)?.to_string();
                t.table = t.table.strip_prefix(&prefix)?.to_string();
                Some(t)
            })
            .collect()
    }

    fn all_triggers(&self) -> Vec<TriggerDef> {
        self.storage.list_triggers()
    }

    fn create_trigger(&mut self, mut def: TriggerDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        def.table = self.qual(&def.table);
        self.storage.create_trigger(def)
    }

    fn drop_trigger(&mut self, name: &str) -> SqlResult<()> {
        self.storage.drop_trigger(&self.qual(name))
    }

    fn routine(&self, name: &str, kind: &str) -> Option<RoutineDef> {
        let r = self.storage.get_routine(&self.qual(name), kind)?;
        let mut r = r;
        r.name = Self::logical(&r.name);
        Some(r)
    }

    fn list_routines(&self) -> Vec<RoutineDef> {
        let prefix = format!("{}.", self.db);
        self.storage
            .list_routines()
            .into_iter()
            .filter_map(|mut r| {
                r.name = r.name.strip_prefix(&prefix)?.to_string();
                Some(r)
            })
            .collect()
    }

    fn all_routines(&self) -> Vec<RoutineDef> {
        self.storage.list_routines()
    }

    fn create_routine(&mut self, mut def: RoutineDef) -> SqlResult<()> {
        def.name = self.qual(&def.name);
        self.storage.create_routine(def)
    }

    fn drop_routine(&mut self, name: &str, kind: &str) -> SqlResult<()> {
        self.storage.drop_routine(&self.qual(name), kind)
    }


    fn drop_table(&mut self, table: &str) -> SqlResult<()> {
        let qualified = self.qual(table);
        self.txn.touch(self.storage, &qualified)?;
        self.txn.drop_table(&qualified)
    }

    fn truncate(&mut self, table: &str) -> SqlResult<()> {
        self.txn.truncate(&self.qual(table))
    }

    fn insert(&mut self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        self.txn.insert(&self.qual(table), rows)
    }

    fn update(&mut self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64> {
        self.txn.update(&self.qual(table), changes)
    }

    fn delete(&mut self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        self.txn.delete(&self.qual(table), ids)
    }

    fn allocate_auto_ids(&mut self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        self.txn.allocate_auto_ids(&self.qual(table), count)
    }

    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>> {
        Ok(self.txn.lookup_unique(&self.qual(table), cols, key))
    }

    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>> {
        Ok(self.txn.row_by_id(&self.qual(table), id))
    }

    fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        Ok(self.txn.lookup_range(&self.qual(table), col, lo, hi))
    }

    fn lookup_index_eq(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
    ) -> SqlResult<Option<Vec<RowId>>> {
        Ok(self.txn.lookup_index_eq(&self.qual(table), cols, values))
    }

    fn lookup_index_range(
        &self,
        table: &str,
        cols: &[usize],
        prefix_values: &[Value],
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        Ok(self.txn.lookup_index_range(
            &self.qual(table),
            cols,
            prefix_values,
            lo,
            hi,
        ))
    }

    fn stats(&self) -> Vec<(String, u64)> {
        self.txn.stats()
    }

    fn databases(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .storage
            .list_tables()
            .into_iter()
            .filter_map(|t| t.name.split_once('.').map(|(db, _)| db.to_string()))
            .chain(
                self.txn
                    .list_tables()
                    .into_iter()
                    .filter_map(|t| t.name.split_once('.').map(|(db, _)| db.to_string())),
            )
            .collect();
        out.push(self.db.clone());
        out.sort();
        out.dedup();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yasql_storage_api::conformance;
    use yasql_storage_memory::MemoryStorage;

    fn setup() -> (MemoryStorage, Txn) {
        let storage = MemoryStorage::new();
        conformance::seed_simple_table(&storage);
        storage
            .insert(
                "t",
                vec![vec![Value::Int(1), Value::Str("a".into()), Value::Null]],
            )
            .unwrap();
        let snap = storage.current_ts();
        (storage, Txn::with_snapshot(snap))
    }

    #[test]
    fn rollback_leaves_storage_untouched() {
        let (storage, mut txn) = setup();
        txn.touch(&storage, "t").unwrap();
        txn.insert("t", vec![vec![Value::Int(2), Value::Str("b".into()), Value::Null]])
            .unwrap();
        assert_eq!(txn.scan("t").unwrap().len(), 2, "transaction sees its own write");
        assert_eq!(storage.scan("t").unwrap().len(), 1, "storage does not");
        txn.rollback();
        assert_eq!(storage.scan("t").unwrap().len(), 1);
    }

    #[test]
    fn commit_applies_the_diff() {
        let (storage, mut txn) = setup();
        txn.touch(&storage, "t").unwrap();
        txn.insert("t", vec![vec![Value::Int(2), Value::Str("b".into()), Value::Null]])
            .unwrap();
        txn.update("t", &[(2, vec![(1, Value::Str("B".into()))])]).unwrap();
        let commits = txn.commits().unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].insert.len(), 1);
        storage.apply_txn(&commits).unwrap();
        let rows = storage.scan("t").unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.values[1] == Value::Str("B".into())));
    }

    #[test]
    fn empty_transaction_commits_nothing() {
        let (_storage, txn) = setup();
        assert!(txn.commits().unwrap().is_empty());
        assert!(txn.is_empty());
    }

    #[test]
    fn delete_is_committed_as_delete() {
        let (storage, mut txn) = setup();
        txn.touch(&storage, "t").unwrap();
        txn.delete("t", &[1]).unwrap();
        let commits = txn.commits().unwrap();
        assert_eq!(commits[0].delete, vec![1]);
        storage.apply_txn(&commits).unwrap();
        assert!(storage.scan("t").unwrap().is_empty());
    }

    #[test]
    fn create_and_drop_inside_transaction() {
        let (storage, mut txn) = setup();
        let mut col = yasql_core::types::Column::new("id", yasql_core::types::DataType::Int);
        col.primary_key = true;
        txn.create_table(TableSchema::new("fresh", vec![col])).unwrap();
        txn.insert("fresh", vec![vec![Value::Int(1)]]).unwrap();
        let commits = txn.commits().unwrap();
        storage.apply_txn(&commits).unwrap();
        assert_eq!(storage.scan("fresh").unwrap().len(), 1);

        let mut txn = Txn::with_snapshot(storage.current_ts());
        txn.touch(&storage, "fresh").unwrap();
        txn.drop_table("fresh").unwrap();
        let commits = txn.commits().unwrap();
        storage.apply_txn(&commits).unwrap();
        assert!(storage.schema("fresh").is_none());
    }

    #[test]
    fn unique_violation_aborts_commit() {
        let storage = MemoryStorage::new();
        let mut id = yasql_core::types::Column::new("id", yasql_core::types::DataType::Int);
        id.primary_key = true;
        storage
            .create_table(TableSchema::new("u", vec![id]))
            .unwrap();
        storage.insert("u", vec![vec![Value::Int(1)]]).unwrap();

        let mut txn = Txn::with_snapshot(storage.current_ts());
        txn.touch(&storage, "u").unwrap();
        // duplicate of an existing row, invisible to the transaction snapshot
        storage.insert("u", vec![vec![Value::Int(2)]]).unwrap();
        txn.insert("u", vec![vec![Value::Int(2)]]).unwrap();
        let commits = txn.commits().unwrap();
        assert_eq!(storage.apply_txn(&commits).unwrap_err().code, 1062);
    }
}
