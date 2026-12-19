use super::*;

impl FastState {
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

    pub(super) fn apply_insert_at(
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
        let groups = &t.unique_cols;
        let sec_cols = &t.secondary_cols;
        let schema = &t.schema;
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
                        if let Some(nk) = unique_key_key_schema(schema, &values, cols) {
                            if let Some(m) = index.groups.get_mut(gi) {
                                set_hash(m, nk, ts, Some(id));
                            }
                        }
                        if cols.len() == 1 {
                            let part =
                                yasql_storage_api::key_part_for_schema_col(schema, cols[0], values.get(cols[0]).unwrap_or(&Value::Null));
                            if part != KeyPart::Null {
                                if let Some(m) = index.ranges.get_mut(gi) {
                                    set_btree(m, part, ts, Some(id));
                                }
                            }
                        }
                    }
                    let new_sk = pk_sort_key(pk_col, id, &values);
                    for (si, cols) in sec_cols.iter().enumerate() {
                        let new_key = index_key_schema(schema, &values, cols);
                        if let Some(m) = index.secondary.get_mut(si) {
                            let rh = m.entry(new_key).or_default();
                            set_btree(rh, new_sk.clone(), ts, true);
                        }
                    }
                    set_btree(&mut t.rows, id, ts, Some(values));
                    continue;
                }
                for (gi, cols) in groups.iter().enumerate() {
                    let old_key = old.as_ref().and_then(|r| unique_key_key_schema(schema, r, cols));
                    let new_key = unique_key_key_schema(schema, &values, cols);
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
                            .map(|r| yasql_storage_api::key_part_for_schema_col(schema, cols[0], r.get(cols[0]).unwrap_or(&Value::Null)));
                        let new_part =
                            yasql_storage_api::key_part_for_schema_col(schema, cols[0], values.get(cols[0]).unwrap_or(&Value::Null));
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
                    let old_key = old.as_ref().map(|r| index_key_schema(schema, r, cols));
                    let new_key = index_key_schema(schema, &values, cols);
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

    pub(super) fn validate_insert_ids(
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

    pub(super) fn check_unique(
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
                    if let Some(k) = unique_key_key_schema(schema, row, cols) {
                        seen.entry(k).or_insert(id);
                    }
                }
            }
            for (id, row) in candidates {
                if let Some(k) = unique_key_key_schema(schema, row, cols) {
                    if seen.contains_key(&k) {
                        return Err(duplicate_error(table, label, row, cols));
                    }
                    seen.insert(k, *id);
                }
            }
        }
        Ok(())
    }

    pub(super) fn update_candidates(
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

    pub(super) fn apply_update_at(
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
        let schema = self
            .tables
            .get(k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .schema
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
                    let old_key = unique_key_key_schema(&schema, &old, cols);
                    let new_key = unique_key_key_schema(&schema, &new_row, cols);
                    if old_key != new_key {
                        if let Some(ok) = old_key {
                            stale.push((gi, ok));
                        }
                        if let Some(nk) = new_key {
                            fresh.push((gi, nk, *id));
                        }
                    }
                    if cols.len() == 1 {
                        let op = yasql_storage_api::key_part_for_schema_col(&schema, cols[0], old.get(cols[0]).unwrap_or(&Value::Null));
                        let np = yasql_storage_api::key_part_for_schema_col(&schema, cols[0], new_row.get(cols[0]).unwrap_or(&Value::Null));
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
                    let old_key = index_key_schema(&schema, &old, cols);
                    let new_key = index_key_schema(&schema, &new_row, cols);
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

    pub(super) fn apply_delete_at(&mut self, table: &str, ids: &[RowId], ts: Ts) -> SqlResult<u64> {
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
        let schema = self
            .tables
            .get(k)
            .ok_or_else(|| table_not_found("yasql", table))?
            .schema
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
                    if let Some(key) = unique_key_key_schema(&schema, &row, cols) {
                        removed.push((gi, key));
                    }
                    if cols.len() == 1 {
                        let part = yasql_storage_api::key_part_for_schema_col(&schema, cols[0], row.get(cols[0]).unwrap_or(&Value::Null));
                        if part != KeyPart::Null {
                            removed_ranges.push((gi, part));
                        }
                    }
                }
                let pk_col = t.pk_col;
                let sk = pk_sort_key(pk_col, *id, &row);
                for (si, cols) in sec_cols.iter().enumerate() {
                    removed_sec.push((si, index_key_schema(&schema, &row, cols), sk.clone()));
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

    pub fn open_read_view(&mut self, ts: Ts) -> u64 {
        self.read_views.open(ts)
    }

    pub fn close_read_view(&mut self, id: u64) {
        if self.read_views.close(id).is_some() {
            self.gc();
        }
    }

    pub fn register_snapshot(&mut self, ts: Ts) {
        let _ = self.read_views.open(ts);
    }

    pub fn unregister_snapshot(&mut self, ts: Ts) {
        self.read_views.close_timestamp(ts);
        self.gc();
    }

    pub fn active_read_views(&self) -> usize {
        self.read_views.len()
    }

    pub fn min_active_snapshot(&self) -> Ts {
        self.read_views.min_timestamp().unwrap_or(self.commit_ts)
    }

    /// Prune versions that no active read view can observe.
    pub fn gc(&mut self) {
        let active = self.read_views.active_timestamps();
        let min = active.iter().next().copied().unwrap_or(self.commit_ts);
        for t in self.tables.values_mut() {
            t.rows.retain(|_, h| !prune_hist(h, &active));
            prune_truncates(&mut t.truncates, min);
        }
        for idx in self.indexes.values_mut() {
            for m in &mut idx.groups {
                m.retain(|_, h| !prune_hist(h, &active));
            }
            for m in &mut idx.ranges {
                m.retain(|_, h| !prune_hist(h, &active));
            }
            for m in &mut idx.secondary {
                for rh in m.values_mut() {
                    rh.retain(|_, h| !prune_bool_hist(h, &active));
                }
                m.retain(|_, rh| !rh.is_empty());
            }
        }
        self.last_gc_ts = self.commit_ts;
    }

    pub fn gc_if_needed(&mut self) {
        if self.commit_ts.saturating_sub(self.last_gc_ts) >= 2048 {
            self.gc();
        }
    }

}
