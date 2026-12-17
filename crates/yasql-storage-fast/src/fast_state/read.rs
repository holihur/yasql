use super::*;

impl FastState {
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
        let schema = &t.schema;
        for (gi, group) in t.unique_cols.iter().enumerate() {
            if group.as_slice() != cols {
                continue;
            }
            let key = key_key_values_schema(schema, values, cols)?;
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
        let schema = &t.schema;
        for (gi, group) in t.unique_cols.iter().enumerate() {
            if group.as_slice() != [col] {
                continue;
            }
            let map = index.ranges.get(gi)?;
            let lo_key = lo.map(|(v, _)| yasql_storage_api::key_part_for_schema_col(schema, col, v));
            let hi_key = hi.map(|(v, _)| yasql_storage_api::key_part_for_schema_col(schema, col, v));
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
        let schema = &t.schema;
        let specs = &t.secondary_cols;
        let pos = specs
            .iter()
            .position(|cols| cols.as_slice() == index_cols)?;
        let map = index.secondary.get(pos)?;
        let prefix: KeyKey = key_key_values_schema(schema, values, index_cols)
            .unwrap_or_else(|| KeyKey::Many(Vec::new()));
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
        let schema = &t.schema;
        let specs = &t.secondary_cols;
        let pos = specs
            .iter()
            .position(|cols| cols.as_slice() == index_cols)?;
        let map = index.secondary.get(pos)?;
        let prefix_parts: Vec<KeyPart> = prefix_values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let col = index_cols.get(i).copied().unwrap_or(0);
                yasql_storage_api::key_part_for_schema_col(schema, col, v)
            })
            .collect();
        let prefix = KeyKey::from_parts(prefix_parts.clone());
        let range_col = index_cols.get(prefix_values.len()).copied().unwrap_or(0);
        let lo_part = lo.map(|(v, inc)| (yasql_storage_api::key_part_for_schema_col(schema, range_col, v), inc));
        let hi_part = hi.map(|(v, inc)| (yasql_storage_api::key_part_for_schema_col(schema, range_col, v), inc));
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
        let prefix_parts: Vec<KeyPart> = prefix_values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let col = cols.get(i).copied().unwrap_or(0);
                yasql_storage_api::key_part_for_schema_col(schema, col, v)
            })
            .collect();
        let prefix = KeyKey::from_parts(prefix_parts.clone());
        let range_col = cols.get(prefix_values.len()).copied().unwrap_or(0);
        let lo_part = lo.map(|(v, inc)| (yasql_storage_api::key_part_for_schema_col(schema, range_col, v), inc));
        let hi_part = hi.map(|(v, inc)| (yasql_storage_api::key_part_for_schema_col(schema, range_col, v), inc));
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
        let prefix: KeyKey = key_key_values_schema(&t.schema, values, cols)
            .unwrap_or_else(|| KeyKey::Many(Vec::new()));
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
        let prefix: KeyKey = key_key_values_schema(&t.schema, values, cols)
            .unwrap_or_else(|| KeyKey::Many(Vec::new()));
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

}
