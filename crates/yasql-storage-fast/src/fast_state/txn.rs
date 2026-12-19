use super::*;

impl FastState {
    // -- transaction commit planning ---------------------------------------

    /// Validate a transaction commit against the current committed state and
    /// produce the concrete operations (fresh row ids for inserts).
    pub fn plan_txn(
        &self,
        commits: &[TableCommit],
        snapshot_ts: Ts,
    ) -> SqlResult<Vec<crate::fast_wal::WalRecord>> {
        use crate::fast_wal::WalRecord;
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

            // final-state unique validation + fresh row ids for inserts.
            // Only rows inserted/updated by this commit can introduce a
            // duplicate, so validate them against the existing unique indexes
            // instead of cloning and scanning the whole table on every write.
            let base_id = if commit.create {
                1
            } else {
                self.next_row_id(&name).unwrap_or(1)
            };
            let mut insert_rows: Vec<(RowId, Vec<Value>)> = Vec::new();
            let mut affected: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
            for (offset, (_old, values)) in commit.insert.iter().enumerate() {
                let rid = base_id + offset as u64;
                affected.insert(rid, values.clone());
                insert_rows.push((rid, values.clone()));
            }
            for (id, patch) in &commit.update {
                if !affected.contains_key(id) {
                    if let Some(row) = self.row_by_id(&name, *id) {
                        affected.insert(*id, row.values);
                    }
                }
                if let Some(row) = affected.get_mut(id) {
                    for (i, v) in patch {
                        if *i < row.len() {
                            row[*i] = v.clone();
                        }
                    }
                }
            }
            for id in &commit.delete {
                affected.remove(id);
            }
            let multi_commit_same_table = commits
                .iter()
                .filter(|c| c.schema.name.eq_ignore_ascii_case(&name) && !c.create && !c.drop)
                .count()
                > 1;
            let prefixed_unique = commit.schema.unique_groups().iter().any(|(_, cols)| {
                yasql_storage_api::explicit_prefixes_for_cols(&commit.schema, cols, true).iter().any(|p| p.is_some())
            });
            if multi_commit_same_table || prefixed_unique {
                let mut after: BTreeMap<RowId, Vec<Value>> = if commit.create {
                    BTreeMap::new()
                } else {
                    self.visible_rows_map(&name)
                };
                for (rid, values) in &insert_rows {
                    after.insert(*rid, values.clone());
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
            } else {
                for (label, cols) in commit.schema.unique_groups() {
                    let mut seen: HashMap<Vec<yasql_storage_api::KeyPart>, RowId> = HashMap::new();
                    for (id, row) in &affected {
                        let Some(key) = yasql_storage_api::unique_key_for_schema(&commit.schema, row, &cols) else { continue };
                        if seen.insert(key, *id).is_some() {
                            return Err(duplicate_error(&name, &label, row, &cols));
                        }
                        if !commit.create {
                            let projected: Vec<Value> = cols
                                .iter()
                                .map(|&c| row.get(c).cloned().unwrap_or(Value::Null))
                                .collect();
                            if let Some(existing) = self.lookup_unique(&name, &cols, &projected) {
                                if !affected.contains_key(&existing) {
                                    return Err(duplicate_error(&name, &label, row, &cols));
                                }
                            }
                        }
                    }
                }
            }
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
    pub fn apply_txn_ops(&mut self, ops: &[crate::fast_wal::WalRecord]) -> SqlResult<()> {
        use crate::fast_wal::WalRecord;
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
    pub(super) fn key_exists(&self, table: &str, cols: &[usize], key: &KeyKey) -> bool {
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
    pub fn validate_batch(&self, recs: &[crate::fast_wal::WalRecord]) -> SqlResult<()> {
        let refs: Vec<&crate::fast_wal::WalRecord> = recs.iter().collect();
        self.validate_batch_refs(&refs)
    }

    #[allow(clippy::needless_lifetimes)]
    pub fn validate_batch_refs<'r>(&self, recs: &[&'r crate::fast_wal::WalRecord]) -> SqlResult<()> {
        use crate::fast_wal::WalRecord;

        if !recs.is_empty() && recs.iter().all(|r| matches!(r, WalRecord::Insert { .. })) {
            struct InsertTable<'a, 'r> {
                key: &'r str,
                t: &'a MemTable,
                schema: &'a TableSchema,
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
                            schema: &t.schema,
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
                let schema = tables[pos].schema;
                let tb = &mut tables[pos];
                for (_id, values) in rows {
                    for (gi, (label, cols)) in tb.t.unique_specs.iter().enumerate() {
                        let Some(key) = unique_key_key_schema(schema, values, cols) else {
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
                WalRecord::CreateDatabase { name, .. } => {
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
                    let schema = sims
                        .get(k)
                        .and_then(|s| s.schema.clone())
                        .or_else(|| live_t.map(|t| t.schema.clone()))
                        .ok_or_else(|| table_not_found("yasql", table))?;
                    let live_index = self.indexes.get(k);
                    if !sims.contains_key(k) {
                        sims.insert(k.to_string(), BatchSim::default());
                    }
                    let sim = sims.get_mut(k).expect("just inserted");
                    let ts = self.commit_ts;
                    for (id, values) in rows {
                        for (gi, (label, cols)) in groups.iter().enumerate() {
                            let Some(key) = unique_key_key_schema(&schema, values, cols) else {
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
                    let schema = sims
                        .get(k)
                        .and_then(|s| s.schema.clone())
                        .or_else(|| live_t.map(|t| t.schema.clone()))
                        .ok_or_else(|| table_not_found("yasql", table))?;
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
                            let old_key = unique_key_key_schema(&schema, &old, cols);
                            let new_key = unique_key_key_schema(&schema, &new_row, cols);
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
                    let schema = sims
                        .get(k)
                        .and_then(|s| s.schema.clone())
                        .or_else(|| live_t.map(|t| t.schema.clone()))
                        .ok_or_else(|| table_not_found("yasql", table))?;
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
                            if let Some(k) = unique_key_key_schema(&schema, &row, cols) {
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
