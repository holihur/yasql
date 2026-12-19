//! Volatile storage engine: the shared in-memory state behind an `RwLock`.
//!
//! Used by `--storage memory`, by unit tests, and as the reference
//! implementation of the [`Storage`] contract.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use yasql_storage_api::locks::LockManager;
use yasql_storage_api::state::State;
use yasql_storage_api::{
    DbLockMode, GapBound, InsertOutcome, KeyPart, RoutineDef, RowId, Storage, StorageKind,
    StoredRow, TableCommit, TableSchema, TriggerDef, UserDef, ViewDef,
};
use yasql_core::types::{IsolationLevel, SqlResult, Value};

pub struct MemoryStorage {
    inner: RwLock<State>,
    scanned: AtomicU64,
    locks: LockManager,
}

impl Default for MemoryStorage {
    fn default() -> Self {
        MemoryStorage::new()
    }
}

impl MemoryStorage {
    pub fn new() -> MemoryStorage {
        MemoryStorage {
            inner: RwLock::new(State::new()),
            scanned: AtomicU64::new(0),
            locks: LockManager::new(),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, State> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }
}

impl Storage for MemoryStorage {
    fn kind(&self) -> StorageKind {
        StorageKind::Memory
    }

    fn list_tables(&self) -> Vec<TableSchema> {
        self.read().list_tables()
    }

    fn schema(&self, table: &str) -> Option<TableSchema> {
        self.read().schema(table)
    }

    fn create_table(&self, schema: TableSchema) -> SqlResult<()> {
        self.write().create_table(schema)
    }

    fn alter_table(&self, schema: TableSchema) -> SqlResult<()> {
        self.write().alter_table_schema(schema)
    }

    fn create_database(&self, name: &str, if_not_exists: bool) -> SqlResult<()> {
        self.write().create_database(name, if_not_exists)
    }

    fn create_database_charset(
        &self,
        name: &str,
        if_not_exists: bool,
        charset: &str,
        collation: &str,
    ) -> SqlResult<()> {
        self.write()
            .create_database_charset(name, if_not_exists, charset, collation)
    }

    fn database_charset(&self, name: &str) -> Option<(String, String)> {
        Some(self.read().database_charset(name))
    }

    fn drop_database(&self, name: &str, if_exists: bool) -> SqlResult<()> {
        self.write().drop_database(name, if_exists)
    }

    fn list_databases(&self) -> Vec<String> {
        self.read().list_databases()
    }

    fn database_exists(&self, name: &str) -> bool {
        self.read().database_exists(name)
    }

    fn create_user(&self, user: UserDef) -> SqlResult<()> {
        self.write().create_user(user)
    }

    fn drop_user(&self, name: &str) -> SqlResult<()> {
        self.write().drop_user(name)
    }

    fn get_user(&self, name: &str) -> Option<UserDef> {
        self.read().get_user(name)
    }

    fn list_users(&self) -> Vec<UserDef> {
        self.read().list_users()
    }

    fn replace_user(&self, user: UserDef) -> SqlResult<()> {
        self.write().replace_user(user)
    }

    fn global_isolation(&self) -> IsolationLevel {
        self.read().global_isolation()
    }

    fn set_global_isolation(&self, level: IsolationLevel) -> SqlResult<()> {
        self.write().set_global_isolation(level);
        Ok(())
    }

    fn set_uncommitted(&self, conn_id: u32, commits: &[TableCommit]) {
        self.write().set_uncommitted(conn_id, commits);
    }

    fn clear_uncommitted(&self, conn_id: u32) {
        self.write().clear_uncommitted(conn_id);
    }

    fn apply_uncommitted_overlay(&self, table: &str, viewer: u32, rows: &mut Vec<StoredRow>) {
        self.read().apply_uncommitted_overlay(table, viewer, rows);
    }

    fn lock_table(
        &self,
        conn_id: u32,
        table: &str,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.locks.lock_table(conn_id, table, mode, wait_ms)
    }

    fn lock_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.locks.lock_row(conn_id, table, row, mode, wait_ms)
    }

    fn probe_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.locks.probe_row(conn_id, table, row, mode, wait_ms)
    }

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
        self.locks
            .lock_gap(conn_id, table, column, lo, hi, mode, wait_ms)
    }

    fn lock_insert_intention(
        &self,
        conn_id: u32,
        table: &str,
        column: &str,
        value: &KeyPart,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.locks
            .lock_insert_intention(conn_id, table, column, value, wait_ms)
    }

    fn lock_checkpoint(&self, conn_id: u32) -> u64 {
        let _ = conn_id;
        self.locks.lock_checkpoint()
    }

    fn rollback_locks_to(&self, conn_id: u32, checkpoint: u64) {
        self.locks.rollback_to(conn_id, checkpoint);
    }

    fn release_locks(&self, conn_id: u32) {
        self.locks.release_all(conn_id);
    }

    fn drop_table(&self, table: &str) -> SqlResult<()> {
        self.write().drop_table(table)
    }

    fn truncate(&self, table: &str) -> SqlResult<()> {
        self.write().truncate(table)
    }

    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        let mut rows = {
            let st = self.read();
            let mut rows = st.scan(table)?;
            if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
                st.apply_uncommitted_overlay(table, viewer, &mut rows);
            }
            rows
        };
        self.scanned.fetch_add(rows.len() as u64, Ordering::Relaxed);
        rows.shrink_to_fit();
        Ok(rows)
    }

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
        let res = self
            .read()
            .index_entries_at(table, cols, prefix_values, lo, hi, snapshot, desc);
        if let Some(entries) = &res {
            self.scanned.fetch_add(entries.len() as u64, Ordering::Relaxed);
        }
        res
    }

    fn table_row_count(&self, table: &str) -> u64 {
        self.read().table_row_count(table)
    }

    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>> {
        self.scanned.fetch_add(1, Ordering::Relaxed);
        Ok(self.read().lookup_unique(table, cols, key))
    }

    fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self.read().lookup_range(table, col, lo, hi);
        if let Some(ids) = &ids {
            self.scanned.fetch_add(ids.len() as u64, Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>> {
        Ok(self.read().row_by_id(table, id))
    }
    fn lookup_index_eq_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .read()
            .lookup_index_eq_at(table, cols, values, snapshot);
        if let Some(ids) = &ids {
            self.scanned.fetch_add(ids.len() as u64, Ordering::Relaxed);
        }
        Ok(ids)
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
        let ids = self.read().lookup_index_range_at(
            table,
            cols,
            prefix_values,
            lo,
            hi,
            snapshot,
        );
        if let Some(ids) = &ids {
            self.scanned.fetch_add(ids.len() as u64, Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn rows_scanned(&self) -> u64 {
        self.scanned.load(Ordering::Relaxed)
    }

    fn insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        self.write().insert(table, rows)
    }

    fn update(&self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64> {
        self.write().update(table, changes)
    }

    fn update_checked(
        &self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        snapshot_ts: u64,
    ) -> SqlResult<u64> {
        self.write().update_checked(table, changes, snapshot_ts)
    }

    fn delete(&self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        self.write().delete(table, ids)
    }

    fn allocate_row_ids(&self, table: &str, count: usize) -> SqlResult<Vec<RowId>> {
        self.write().reserve_row_ids(table, count)
    }

    fn allocate_auto_ids(&self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        self.write().allocate_auto_ids(table, count)
    }

    fn auto_counter(&self, table: &str) -> Option<i64> {
        self.read().auto_counter(table)
    }

    fn create_view(&self, def: ViewDef) -> SqlResult<()> {
        self.write().create_view(def)
    }

    fn replace_view(&self, def: ViewDef) -> SqlResult<()> {
        self.write().replace_view(def)
    }

    fn drop_view(&self, name: &str) -> SqlResult<()> {
        self.write().drop_view(name)
    }

    fn get_view(&self, name: &str) -> Option<ViewDef> {
        self.read().get_view(name)
    }

    fn list_views(&self) -> Vec<ViewDef> {
        self.read().list_views()
    }

    fn create_trigger(&self, def: TriggerDef) -> SqlResult<()> {
        self.write().create_trigger(def)
    }

    fn drop_trigger(&self, name: &str) -> SqlResult<()> {
        self.write().drop_trigger(name)
    }

    fn list_triggers(&self) -> Vec<TriggerDef> {
        self.read().list_triggers()
    }

    fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef> {
        self.read().triggers_for_table(table)
    }

    fn has_triggers(&self, table: &str) -> bool {
        self.read().has_triggers_for_table(table)
    }

    fn has_fk_involvement(&self, table: &str) -> bool {
        self.read().has_fk_involvement(table)
    }

    fn needs_implicit_txn(&self, table: &str) -> bool {
        self.read().needs_implicit_txn(table)
    }

    fn create_routine(&self, def: RoutineDef) -> SqlResult<()> {
        self.write().create_routine(def)
    }

    fn drop_routine(&self, name: &str, kind: &str) -> SqlResult<()> {
        self.write().drop_routine(name, kind)
    }

    fn get_routine(&self, name: &str, kind: &str) -> Option<RoutineDef> {
        self.read().get_routine(name, kind)
    }

    fn list_routines(&self) -> Vec<RoutineDef> {
        self.read().list_routines()
    }

    fn scan_from(&self, table: &str, start: RowId, limit: usize) -> SqlResult<Vec<StoredRow>> {
        let rows = self.read().scan_from(table, start, limit)?;
        self.scanned.fetch_add(rows.len() as u64, Ordering::Relaxed);
        Ok(rows)
    }

    fn insert_with_ids(&self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<u64> {
        let count = rows.len() as u64;
        self.write().insert_with_ids(table, rows)?;
        Ok(count)
    }

    fn current_ts(&self) -> u64 {
        self.read().current_ts()
    }

    fn scan_at(&self, table: &str, snapshot: u64) -> SqlResult<Vec<StoredRow>> {
        let rows = {
            let st = self.read();
            let mut rows = st.scan_at(table, snapshot)?;
            if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
                st.apply_uncommitted_overlay(table, viewer, &mut rows);
            }
            rows
        };
        self.scanned.fetch_add(rows.len() as u64, Ordering::Relaxed);
        Ok(rows)
    }

    fn scan_filtered_at(
        &self,
        table: &str,
        snapshot: u64,
        pred: &mut dyn FnMut(&[Value]) -> bool,
    ) -> SqlResult<Vec<StoredRow>> {
        if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
            let st = self.read();
            let mut rows = st.scan_at(table, snapshot)?;
            st.apply_uncommitted_overlay(table, viewer, &mut rows);
            let examined = rows.len() as u64;
            let rows = rows.into_iter().filter(|r| pred(&r.values)).collect();
            self.scanned.fetch_add(examined, Ordering::Relaxed);
            return Ok(rows);
        }
        let (rows, examined) = self.read().scan_filtered_at(table, snapshot, pred)?;
        self.scanned.fetch_add(examined, Ordering::Relaxed);
        Ok(rows)
    }

    fn lookup_unique_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<RowId>> {
        self.scanned.fetch_add(1, Ordering::Relaxed);
        Ok(self.read().lookup_unique_at(table, cols, key, snapshot))
    }

    fn get_row_at(&self, table: &str, id: RowId, snapshot: u64) -> SqlResult<Option<StoredRow>> {
        Ok(self.read().row_by_id_at(table, id, snapshot))
    }

    fn lookup_range_at(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self.read().lookup_range_at(table, col, lo, hi, snapshot);
        if let Some(ids) = &ids {
            self.scanned.fetch_add(ids.len() as u64, Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn register_snapshot(&self, ts: u64) {
        self.write().register_snapshot(ts);
    }

    fn open_read_view(&self, snapshot_ts: u64) -> u64 {
        self.write().open_read_view(snapshot_ts)
    }

    fn close_read_view(&self, view_id: u64) {
        self.write().close_read_view(view_id);
    }

    fn active_read_view_count(&self) -> usize {
        self.read().active_read_views()
    }

    fn pin_snapshot(&self) -> u64 {
        let mut st = self.write();
        let ts = st.current_ts();
        st.register_snapshot(ts);
        ts
    }

    fn unpin_snapshot(&self, ts: u64) {
        self.write().unregister_snapshot(ts);
    }

    fn unregister_snapshot(&self, ts: u64) {
        self.write().unregister_snapshot(ts);
    }

    fn commit_txn(&self, commits: &[TableCommit], snapshot_ts: u64) -> SqlResult<()> {
        let mut st = self.write();
        let ops = st.plan_txn(commits, snapshot_ts)?;
        st.apply_txn_ops(&ops)
    }

    fn stats(&self) -> Vec<(String, u64)> {
        let state = self.read();
        let (tables, rows, bytes) = state.row_counts();
        vec![
            ("tables".to_string(), tables),
            ("rows".to_string(), rows),
            ("bytes".to_string(), bytes),
            ("rows_scanned".to_string(), self.rows_scanned()),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conformance() {
        let storage = MemoryStorage::new();
        yasql_storage_api::conformance::run_conformance(&storage);
    }

    #[test]
    fn kv_storage_interface_conformance() {
        let storage = MemoryStorage::new();
        yasql_storage_api::kv::run_kv_conformance(&storage);
    }

    #[test]
    fn scan_is_ordered_by_row_id() {
        let s = MemoryStorage::new();
        yasql_storage_api::conformance::seed_simple_table(&s);
        let rows = s.scan("t").unwrap();
        let ids: Vec<RowId> = rows.iter().map(|r| r.id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted);
    }

    #[test]
    fn concurrent_writers_stay_consistent() {
        use std::sync::Arc;
        use std::thread;

        let s = Arc::new(MemoryStorage::new());
        yasql_storage_api::conformance::seed_simple_table(s.as_ref());
        let mut handles = Vec::new();
        for w in 0..4 {
            let s = s.clone();
            handles.push(thread::spawn(move || {
                for i in 0..50 {
                    s.insert("t", vec![vec![Value::Int(w * 100 + i), Value::Str("x".into())]])
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(s.row_count("t"), 200);
        let ids: Vec<RowId> = s.scan("t").unwrap().iter().map(|r| r.id).collect();
        let unique: std::collections::BTreeSet<RowId> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len(), "row ids must be unique");
    }
}
