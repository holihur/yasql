use super::*;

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
        self.create_database_charset(name, if_not_exists, "utf8mb4", "utf8mb4_0900_bin")
    }

    pub fn create_database_charset(
        &mut self,
        name: &str,
        if_not_exists: bool,
        charset: &str,
        collation: &str,
    ) -> SqlResult<()> {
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
        self.databases.insert(n.clone());
        self.database_charsets
            .insert(n, (charset.to_string(), collation.to_string()));
        Ok(())
    }

    pub fn database_charset(&self, name: &str) -> (String, String) {
        self.database_charsets
            .get(&key_dir(name))
            .cloned()
            .unwrap_or_else(|| ("utf8mb4".to_string(), "utf8mb4_0900_bin".to_string()))
    }

    pub fn drop_database(&mut self, name: &str, if_exists: bool) -> SqlResult<()> {
        let n = key_dir(name);
        self.database_charsets.remove(&n);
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

    pub(super) fn next_ts(&mut self) -> Ts {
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

    pub(super) fn table(&self, table: &str) -> SqlResult<&MemTable> {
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
                let old_cols = t.schema.columns.clone();
                let new_cols = schema.columns.clone();
                for hist in t.rows.values_mut() {
                    for vals in hist.values_mut() {
                        let mut used = vec![false; old_cols.len()];
                        let next: Vec<Value> = new_cols
                            .iter()
                            .enumerate()
                            .map(|(idx, c)| {
                                if let Some(pos) = old_cols.iter().enumerate().position(|(j, oc)| {
                                    !used[j] && oc.name.eq_ignore_ascii_case(&c.name)
                                }) {
                                    used[pos] = true;
                                    vals.get(pos).cloned().unwrap_or(Value::Null)
                                } else if let Some(oc) = old_cols.get(idx) {
                                    let old_name_removed = !new_cols
                                        .iter()
                                        .any(|nc| nc.name.eq_ignore_ascii_case(&oc.name));
                                    if !used[idx]
                                        && old_name_removed
                                        && oc.ty == c.ty
                                        && oc.type_name == c.type_name
                                        && oc.nullable == c.nullable
                                    {
                                        used[idx] = true;
                                        vals.get(idx).cloned().unwrap_or(Value::Null)
                                    } else {
                                        c.default.clone().unwrap_or(Value::Null)
                                    }
                                } else {
                                    c.default.clone().unwrap_or(Value::Null)
                                }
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
}
