use super::*;
use super::engine::*;
use super::replay::*;
use yasql_storage_api::{DbLockMode, GapBound, 
    InsertOutcome, KeyPart, RoutineDef, RowId, Storage, StorageKind, StoredRow,
    TableSchema, TableCommit, TriggerDef, UserDef, ViewDef,
};
use yasql_storage_api::record::WalRecord;
use yasql_core::types::{IsolationLevel, MysqlError, SqlResult, Value};

impl Storage for WalStorage {
    fn kind(&self) -> StorageKind {
        StorageKind::Wal
    }

    fn list_tables(&self) -> Vec<TableSchema> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_tables()
    }

    fn schema(&self, table: &str) -> Option<TableSchema> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .schema(table)
    }

    fn create_table(&self, schema: TableSchema) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateTable(schema)).map(|_| ())
    }

    fn alter_table(&self, schema: TableSchema) -> SqlResult<()> {
        self.submit_op(WalRecord::AlterTable(schema)).map(|_| ())
    }

    fn create_database(&self, name: &str, if_not_exists: bool) -> SqlResult<()> {
        self.create_database_charset(name, if_not_exists, "utf8mb4", "utf8mb4_0900_bin")
    }

    fn create_database_charset(
        &self,
        name: &str,
        if_not_exists: bool,
        charset: &str,
        collation: &str,
    ) -> SqlResult<()> {
        {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            if st.database_exists(name) {
                if if_not_exists {
                    return Ok(());
                }
                return Err(MysqlError::new(
                    1007,
                    "HY000",
                    format!("Can't create database '{}'; database exists", name),
                ));
            }
        }
        self.submit_op(WalRecord::CreateDatabase {
            name: name.to_string(),
            charset: charset.to_string(),
            collation: collation.to_string(),
        })
        .map(|_| ())
    }

    fn database_charset(&self, name: &str) -> Option<(String, String)> {
        Some(
            self.inner
                .state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .database_charset(name),
        )
    }

    fn drop_database(&self, name: &str, if_exists: bool) -> SqlResult<()> {
        {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            if !st.database_exists(name) {
                if if_exists {
                    return Ok(());
                }
                return Err(MysqlError::new(
                    1008,
                    "HY000",
                    format!("Can't drop database '{}'; database doesn't exist", name),
                ));
            }
        }
        self.submit_op(WalRecord::DropDatabase {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn list_databases(&self) -> Vec<String> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_databases()
    }

    fn database_exists(&self, name: &str) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .database_exists(name)
    }

    fn create_user(&self, user: UserDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateUser(user)).map(|_| ())
    }

    fn drop_user(&self, name: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropUser {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn get_user(&self, name: &str) -> Option<UserDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_user(name)
    }

    fn list_users(&self) -> Vec<UserDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_users()
    }

    fn replace_user(&self, user: UserDef) -> SqlResult<()> {
        self.submit_op(WalRecord::ReplaceUser(user)).map(|_| ())
    }

    fn global_isolation(&self) -> IsolationLevel {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .global_isolation()
    }

    fn set_global_isolation(&self, level: IsolationLevel) -> SqlResult<()> {
        self.submit_op(WalRecord::SetGlobalIsolation {
            level: level.as_u8(),
        })
        .map(|_| ())
    }

    fn set_uncommitted(&self, conn_id: u32, commits: &[TableCommit]) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .set_uncommitted(conn_id, commits);
    }

    fn clear_uncommitted(&self, conn_id: u32) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear_uncommitted(conn_id);
    }

    fn apply_uncommitted_overlay(&self, table: &str, viewer: u32, rows: &mut Vec<StoredRow>) {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .apply_uncommitted_overlay(table, viewer, rows);
    }

    fn lock_table(
        &self,
        conn_id: u32,
        table: &str,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.inner.locks.lock_table(conn_id, table, mode, wait_ms)
    }

    fn lock_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.inner.locks.lock_row(conn_id, table, row, mode, wait_ms)
    }

    fn probe_row(
        &self,
        conn_id: u32,
        table: &str,
        row: RowId,
        mode: DbLockMode,
        wait_ms: u64,
    ) -> SqlResult<()> {
        self.inner.locks.probe_row(conn_id, table, row, mode, wait_ms)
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
        self.inner
            .locks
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
        self.inner
            .locks
            .lock_insert_intention(conn_id, table, column, value, wait_ms)
    }

    fn lock_checkpoint(&self, conn_id: u32) -> u64 {
        let _ = conn_id;
        self.inner.locks.lock_checkpoint()
    }

    fn rollback_locks_to(&self, conn_id: u32, checkpoint: u64) {
        self.inner.locks.rollback_to(conn_id, checkpoint);
    }

    fn release_locks(&self, conn_id: u32) {
        self.inner.locks.release_all(conn_id);
    }

    fn drop_table(&self, table: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropTable(table.to_string()))
            .map(|_| ())
    }

    fn truncate(&self, table: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::Truncate(table.to_string()))
            .map(|_| ())
    }

    fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        let rows = {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            let mut rows = st.scan(table)?;
            if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
                st.apply_uncommitted_overlay(table, viewer, &mut rows);
            }
            rows
        };
        self.inner
            .scanned
            .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        let (rec, outcome) = self.prepare_insert(table, rows)?;
        match submit_job(
            &self.inner,
            JobBody::Prepared(rec),
            JobPayload::Insert(outcome),
        )? {
            OkVal::Insert(o) => Ok(o),
            _ => Ok(InsertOutcome {
                row_ids: Vec::new(),
                auto_ids: Vec::new(),
            }),
        }
    }

    fn insert_auto(
        &self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
    ) -> SqlResult<InsertOutcome> {
        let schema = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .schema(table)
            .ok_or_else(|| err_table_missing(table))?;
        let multi = rows.len() > 1 || schema.auto_increment_column().map(|_| true).unwrap_or(false);
        let ids = self.reserve_row_ids(table, rows.len())?;
        let initial = self.initial_auto(table)?;
        let mut rows = rows;
        let auto_ids: Vec<i64> = {
            let mut map = self
                .inner
                .auto_allocs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur = map.entry(table.to_string()).or_insert(initial);
            let mut auto_ids = Vec::with_capacity(rows.len());
            for r in rows.iter_mut() {
                if yasql_storage_api::needs_auto_value(r.get(auto_col)) {
                    if let Some(slot) = r.get_mut(auto_col) {
                        *slot = Value::Int(*cur);
                    }
                    *cur += 1;
                } else if let Some(n) = r.get(auto_col).and_then(yasql_storage_api::value_i64) {
                    if n >= *cur {
                        *cur = n.saturating_add(1);
                    }
                }
                auto_ids.push(r.get(auto_col).and_then(yasql_storage_api::value_i64).unwrap_or(0));
            }
            auto_ids
        };
        let _ = multi;
        let with_ids: Vec<(RowId, Vec<Value>)> = ids.iter().copied().zip(rows).collect();
        let outcome = InsertOutcome {
            row_ids: ids,
            auto_ids,
        };
        let rec = WalRecord::Insert {
            table: table.to_string(),
            rows: with_ids,
        };
        match submit_job(
            &self.inner,
            JobBody::Prepared(rec),
            JobPayload::Insert(outcome),
        )? {
            OkVal::Insert(o) => Ok(o),
            _ => Ok(InsertOutcome {
                row_ids: Vec::new(),
                auto_ids: Vec::new(),
            }),
        }
    }

    fn update(&self, table: &str, changes: &[(RowId, Vec<(usize, Value)>)]) -> SqlResult<u64> {
        self.submit_op(WalRecord::Update {
            table: table.to_string(),
            changes: changes.to_vec(),
        })
    }

    fn update_checked(
        &self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
        snapshot_ts: u64,
    ) -> SqlResult<u64> {
        match submit_job(
            &self.inner,
            JobBody::UpdateChecked {
                table: table.to_string(),
                changes: changes.to_vec(),
                snapshot_ts,
            },
            JobPayload::Unit,
        )? {
            OkVal::Count(n) => Ok(n),
            _ => Ok(0),
        }
    }

    fn delete(&self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        self.submit_op(WalRecord::Delete {
            table: table.to_string(),
            ids: ids.to_vec(),
        })
    }

    fn allocate_row_ids(&self, table: &str, count: usize) -> SqlResult<Vec<RowId>> {
        self.reserve_row_ids(table, count)
    }

    fn allocate_auto_ids(&self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let initial = self.initial_auto(table)?;
        let first = {
            let mut map = self
                .inner
                .auto_allocs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur = map.entry(table.to_string()).or_insert(initial);
            let first = *cur;
            *cur += count as i64;
            first
        };
        let ids: Vec<i64> = (first..first + count as i64).collect();
        let rec = WalRecord::AllocateIds {
            table: table.to_string(),
            first,
            count: count as u64,
        };
        match submit_job(
            &self.inner,
            JobBody::Prepared(rec),
            JobPayload::Ids(ids),
        )? {
            OkVal::Ids(ids) => Ok(ids),
            _ => Ok(Vec::new()),
        }
    }

    fn auto_counter(&self, table: &str) -> Option<i64> {
        if let Some(v) = self
            .inner
            .auto_allocs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(table)
            .copied()
        {
            return Some(v);
        }
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
    }

    fn scan_from(&self, table: &str, start: RowId, limit: usize) -> SqlResult<Vec<StoredRow>> {
        let rows = self.inner.state.read().unwrap_or_else(|e| e.into_inner()).scan_from(table, start, limit)?;
        self.inner.scanned.fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn insert_with_ids(&self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<u64> {
        self.submit_op(WalRecord::Insert {
            table: table.to_string(),
            rows,
        })
    }

    fn create_view(&self, def: ViewDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateView {
            name: def.name,
            columns: def.columns,
            query_sql: def.query_sql,
        })
        .map(|_| ())
    }

    fn replace_view(&self, def: ViewDef) -> SqlResult<()> {
        self.submit_op(WalRecord::ReplaceView {
            name: def.name,
            columns: def.columns,
            query_sql: def.query_sql,
        })
        .map(|_| ())
    }

    fn drop_view(&self, name: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropView {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn get_view(&self, name: &str) -> Option<ViewDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_view(name)
    }

    fn list_views(&self) -> Vec<ViewDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_views()
    }

    fn create_trigger(&self, def: TriggerDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateTrigger {
            name: def.name,
            table: def.table,
            timing: def.timing,
            event: def.event,
            body_sql: def.body_sql,
        })
        .map(|_| ())
    }

    fn drop_trigger(&self, name: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropTrigger {
            name: name.to_string(),
        })
        .map(|_| ())
    }

    fn list_triggers(&self) -> Vec<TriggerDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_triggers()
    }

    fn triggers_for_table(&self, table: &str) -> Vec<TriggerDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .triggers_for_table(table)
    }

    fn has_triggers(&self, table: &str) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .has_triggers_for_table(table)
    }

    fn has_fk_involvement(&self, table: &str) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .has_fk_involvement(table)
    }

    fn needs_implicit_txn(&self, table: &str) -> bool {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .needs_implicit_txn(table)
    }

    fn create_routine(&self, def: RoutineDef) -> SqlResult<()> {
        self.submit_op(WalRecord::CreateRoutine {
            name: def.name,
            kind: def.kind,
            params_sql: def.params_sql,
            returns_sql: def.returns_sql,
            body_sql: def.body_sql,
        })
        .map(|_| ())
    }

    fn drop_routine(&self, name: &str, kind: &str) -> SqlResult<()> {
        self.submit_op(WalRecord::DropRoutine {
            name: name.to_string(),
            kind: kind.to_string(),
        })
        .map(|_| ())
    }

    fn get_routine(&self, name: &str, kind: &str) -> Option<RoutineDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_routine(name, kind)
    }

    fn list_routines(&self) -> Vec<RoutineDef> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list_routines()
    }

    fn flush(&self) -> SqlResult<()> {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .file
            .sync_data()
            .map_err(io_err)
    }

    fn checkpoint(&self) -> SqlResult<()> {
        WalStorage::checkpoint(self)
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
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .index_entries_at(table, cols, prefix_values, lo, hi, snapshot, desc);
        if let Some(entries) = &res {
            self.inner
                .scanned
                .fetch_add(entries.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        res
    }

    fn table_row_count(&self, table: &str) -> u64 {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .table_row_count(table)
    }

    fn lookup_unique(&self, table: &str, cols: &[usize], key: &[Value]) -> SqlResult<Option<RowId>> {
        self.inner
            .scanned
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_unique(table, cols, key))
    }

    fn get_row(&self, table: &str, id: RowId) -> SqlResult<Option<StoredRow>> {
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .row_by_id(table, id))
    }

    fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_range(table, col, lo, hi);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn current_ts(&self) -> u64 {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current_ts()
    }

    fn scan_at(&self, table: &str, snapshot: u64) -> SqlResult<Vec<StoredRow>> {
        let rows = {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            let mut rows = st.scan_at(table, snapshot)?;
            if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
                st.apply_uncommitted_overlay(table, viewer, &mut rows);
            }
            rows
        };
        self.inner
            .scanned
            .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn scan_filtered_at(
        &self,
        table: &str,
        snapshot: u64,
        pred: &mut dyn FnMut(&[Value]) -> bool,
    ) -> SqlResult<Vec<StoredRow>> {
        if let Some(viewer) = yasql_storage_api::dirty_view_conn() {
            let st = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            let mut rows = st.scan_at(table, snapshot)?;
            st.apply_uncommitted_overlay(table, viewer, &mut rows);
            let examined = rows.len() as u64;
            let rows = rows.into_iter().filter(|r| pred(&r.values)).collect();
            self.inner
                .scanned
                .fetch_add(examined, std::sync::atomic::Ordering::Relaxed);
            return Ok(rows);
        }
        let (rows, examined) = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .scan_filtered_at(table, snapshot, pred)?;
        self.inner
            .scanned
            .fetch_add(examined, std::sync::atomic::Ordering::Relaxed);
        Ok(rows)
    }

    fn lookup_unique_at(
        &self,
        table: &str,
        cols: &[usize],
        key: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<RowId>> {
        self.inner
            .scanned
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_unique_at(table, cols, key, snapshot))
    }

    fn get_row_at(&self, table: &str, id: RowId, snapshot: u64) -> SqlResult<Option<StoredRow>> {
        Ok(self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .row_by_id_at(table, id, snapshot))
    }
    fn lookup_index_eq_at(
        &self,
        table: &str,
        cols: &[usize],
        values: &[Value],
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_index_eq_at(table, cols, values, snapshot);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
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
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_index_range_at(table, cols, prefix_values, lo, hi, snapshot);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn lookup_range_at(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
        snapshot: u64,
    ) -> SqlResult<Option<Vec<RowId>>> {
        let ids = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_range_at(table, col, lo, hi, snapshot);
        if let Some(ids) = &ids {
            self.inner
                .scanned
                .fetch_add(ids.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(ids)
    }

    fn register_snapshot(&self, ts: u64) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .register_snapshot(ts);
    }

    fn open_read_view(&self, snapshot_ts: u64) -> u64 {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .open_read_view(snapshot_ts)
    }

    fn close_read_view(&self, view_id: u64) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .close_read_view(view_id);
    }

    fn active_read_view_count(&self) -> usize {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active_read_views()
    }

    fn pin_snapshot(&self) -> u64 {
        let mut st = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
        let ts = st.current_ts();
        st.register_snapshot(ts);
        ts
    }

    fn unpin_snapshot(&self, ts: u64) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .unregister_snapshot(ts);
    }

    fn unregister_snapshot(&self, ts: u64) {
        self.inner
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .unregister_snapshot(ts);
    }

    fn commit_txn(&self, commits: &[TableCommit], snapshot_ts: u64) -> SqlResult<()> {
        let _ = submit_job(
            &self.inner,
            JobBody::Txn {
                commits: commits.to_vec(),
                snapshot_ts,
            },
            JobPayload::Unit,
        )?;
        Ok(())
    }

    fn stats(&self) -> Vec<(String, u64)> {
        let (tables, rows, bytes) = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .row_counts();
        let wal = self.inner.wal.lock().unwrap_or_else(|e| e.into_inner());
        let scanned = self
            .inner
            .scanned
            .load(std::sync::atomic::Ordering::Relaxed);
        vec![
            ("tables".to_string(), tables),
            ("rows".to_string(), rows),
            ("bytes".to_string(), bytes),
            ("wal_bytes".to_string(), wal.len),
            ("wal_syncs".to_string(), wal.syncs),
            (
                "wal_batches".to_string(),
                self.inner
                    .wal_batches
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            ("wal_records".to_string(), wal.records),
            ("rows_scanned".to_string(), scanned),
        ]
    }

    fn rows_scanned(&self) -> u64 {
        self.inner
            .scanned
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}
