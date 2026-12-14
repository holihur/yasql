//! In-memory table state shared by the volatile and the WAL-backed engines.
//!
//! Keeping the state transitions in one place guarantees that replaying a log
//! produces exactly the state the live engine had, which is what makes the
//! persistent engine's recovery trustworthy.
//!
//! Unique/primary keys maintain a hash index per constraint group, so point
//! lookups (`WHERE id = ...`) do not scan the table.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{
    duplicate_error, table_not_found, unique_key, value_i64, InsertOutcome, KeyPart, RowId,
    StoredRow, TableSchema,
};
use crate::types::{MysqlError, SqlResult, Value};

#[derive(Debug, Clone)]
pub(crate) struct MemTable {
    pub schema: TableSchema,
    pub rows: BTreeMap<RowId, Vec<Value>>,
    pub next_row_id: RowId,
    pub next_auto: i64,
}

/// One hash map per unique group (primary key first), mapping the key tuple to
/// the row id.
#[derive(Debug, Clone, Default)]
struct TableIndex {
    groups: Vec<HashMap<Vec<KeyPart>, RowId>>,
    /// Ordered map per single-column unique group, for range scans.
    ranges: Vec<BTreeMap<KeyPart, RowId>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct State {
    pub tables: BTreeMap<String, MemTable>,
    indexes: BTreeMap<String, TableIndex>,
}

pub(crate) fn key(name: &str) -> String {
    name.to_ascii_lowercase()
}

impl State {
    pub fn new() -> State {
        State::default()
    }

    pub fn list_tables(&self) -> Vec<TableSchema> {
        self.tables.values().map(|t| t.schema.clone()).collect()
    }

    pub fn schema(&self, table: &str) -> Option<TableSchema> {
        self.tables.get(&key(table)).map(|t| t.schema.clone())
    }

    pub fn has_table(&self, table: &str) -> bool {
        self.tables.contains_key(&key(table))
    }

    fn table(&self, table: &str) -> SqlResult<&MemTable> {
        self.tables
            .get(&key(table))
            .ok_or_else(|| table_not_found("yasql", table))
    }

    fn table_mut(&mut self, table: &str) -> SqlResult<&mut MemTable> {
        self.tables
            .get_mut(&key(table))
            .ok_or_else(|| table_not_found("yasql", table))
    }

    pub fn create_table(&mut self, schema: TableSchema) -> SqlResult<()> {
        let k = key(&schema.name);
        if self.tables.contains_key(&k) {
            return Err(MysqlError::new(
                1050,
                "42S01",
                format!("Table '{}' already exists", schema.name),
            ));
        }
        let groups = schema.unique_groups().len();
        self.tables.insert(
            k.clone(),
            MemTable {
                schema,
                rows: BTreeMap::new(),
                next_row_id: 1,
                next_auto: 1,
            },
        );
        self.indexes.insert(
            k,
            TableIndex {
                groups: vec![HashMap::new(); groups],
                ranges: vec![BTreeMap::new(); groups],
            },
        );
        Ok(())
    }

    pub fn drop_table(&mut self, table: &str) -> SqlResult<()> {
        self.indexes.remove(&key(table));
        match self.tables.remove(&key(table)) {
            Some(_) => Ok(()),
            None => Err(MysqlError::new(
                1051,
                "42S02",
                format!("Unknown table '{}'", table),
            )),
        }
    }

    pub fn truncate(&mut self, table: &str) -> SqlResult<()> {
        let k = key(table);
        let t = self.table_mut(table)?;
        t.rows.clear();
        t.next_auto = 1;
        if let Some(idx) = self.indexes.get_mut(&k) {
            for group in &mut idx.groups {
                group.clear();
            }
            for range in &mut idx.ranges {
                range.clear();
            }
        }
        Ok(())
    }

    pub fn scan(&self, table: &str) -> SqlResult<Vec<StoredRow>> {
        let t = self.table(table)?;
        Ok(t
            .rows
            .iter()
            .map(|(id, values)| StoredRow::new(*id, values.clone()))
            .collect())
    }

    pub fn row_by_id(&self, table: &str, id: RowId) -> Option<StoredRow> {
        self.tables
            .get(&key(table))
            .and_then(|t| t.rows.get(&id))
            .map(|values| StoredRow::new(id, values.clone()))
    }

    /// Index-backed point lookup on a unique/primary key.
    pub fn lookup_unique(&self, table: &str, cols: &[usize], values: &[Value]) -> Option<RowId> {
        let k = key(table);
        let schema = self.schema(table)?;
        let index = self.indexes.get(&k)?;
        for (gi, (_, group)) in schema.unique_groups().iter().enumerate() {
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
            return index.groups.get(gi).and_then(|m| m.get(&parts).copied());
        }
        None
    }

    /// Range scan over a single-column unique/primary key.
    /// `lo`/`hi` are `(bound, inclusive)` pairs.
    pub fn lookup_range(
        &self,
        table: &str,
        col: usize,
        lo: Option<(&Value, bool)>,
        hi: Option<(&Value, bool)>,
    ) -> Option<Vec<RowId>> {
        let k = key(table);
        let schema = self.schema(table)?;
        let index = self.indexes.get(&k)?;
        for (gi, (_, group)) in schema.unique_groups().iter().enumerate() {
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
            return Some(map.range((start, end)).map(|(_, id)| *id).collect());
        }
        None
    }

    /// Append rows with freshly assigned ids, mirroring MySQL's auto-increment
    /// semantics (explicit values push the counter forward).
    pub fn insert(&mut self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<InsertOutcome> {
        let start = self
            .next_row_id(table)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let ids: Vec<RowId> = (start..start + rows.len() as u64).collect();
        self.validate_insert_ids(table, &ids, &rows)?;
        let with_ids: Vec<(RowId, Vec<Value>)> = ids.iter().copied().zip(rows.into_iter()).collect();
        self.apply_insert(table, with_ids)?;
        Ok(InsertOutcome { row_ids: ids })
    }

    fn apply_insert(&mut self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<()> {
        let k = key(table);
        let t = self
            .tables
            .get_mut(&k)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let auto_idx = t.schema.auto_increment_column();
        let groups = t.schema.unique_groups();

        // (group index, key tuple) pairs to register in the index
        let mut index_entries: Vec<(usize, Vec<KeyPart>, RowId)> = Vec::new();
        let mut range_entries: Vec<(usize, KeyPart, RowId)> = Vec::new();
        for (id, values) in rows {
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
            for (gi, (_, cols)) in groups.iter().enumerate() {
                if let Some(key) = unique_key(&values, cols) {
                    index_entries.push((gi, key, id));
                }
            }
            for (gi, (_, cols)) in groups.iter().enumerate() {
                if cols.len() == 1 {
                    let part = super::key_part(values.get(cols[0]).unwrap_or(&Value::Null));
                    if part != KeyPart::Null {
                        range_entries.push((gi, part, id));
                    }
                }
            }
            t.rows.insert(id, values);
        }

        if let Some(index) = self.indexes.get_mut(&k) {
            for (gi, key, id) in index_entries {
                if let Some(map) = index.groups.get_mut(gi) {
                    map.insert(key, id);
                }
            }
            for (gi, key, id) in range_entries {
                if let Some(map) = index.ranges.get_mut(gi) {
                    map.insert(key, id);
                }
            }
        }
        Ok(())
    }

    /// Write rows under explicit ids (durable engines / transaction commit).
    /// Unique keys are enforced.
    pub fn insert_with_ids(&mut self, table: &str, rows: Vec<(RowId, Vec<Value>)>) -> SqlResult<()> {
        let ids: Vec<RowId> = rows.iter().map(|(id, _)| *id).collect();
        let values: Vec<Vec<Value>> = rows.iter().map(|(_, v)| v.clone()).collect();
        self.validate_insert_ids(table, &ids, &values)?;
        self.apply_insert(table, rows)
    }

    /// Replay path: the log was validated before it was written, so constraints
    /// must not be re-checked here (a replay may pass through intermediate
    /// states).
    pub fn insert_with_ids_unchecked(
        &mut self,
        table: &str,
        rows: Vec<(RowId, Vec<Value>)>,
    ) -> SqlResult<()> {
        self.apply_insert(table, rows)
    }

    fn validate_insert_ids(&self, table: &str, ids: &[RowId], rows: &[Vec<Value>]) -> SqlResult<()> {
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

    /// Validate an insert without applying it (durable engines must reject a
    /// mutation before it reaches the log).
    pub fn validate_insert(&self, table: &str, rows: &[Vec<Value>]) -> SqlResult<()> {
        let start = self
            .next_row_id(table)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let ids: Vec<RowId> = (start..start + rows.len() as u64).collect();
        self.validate_insert_ids(table, &ids, rows)
    }

    /// Validate an update without applying it.
    pub fn validate_update(
        &self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
    ) -> SqlResult<()> {
        let schema = self
            .schema(table)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let (candidates, skip) = self.update_candidates(table, changes)?;
        let refs: Vec<(RowId, &[Value])> = candidates
            .iter()
            .map(|(id, row)| (*id, row.as_slice()))
            .collect();
        self.check_unique(table, &schema, &refs, &skip)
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
            .get(&key(table))
            .ok_or_else(|| table_not_found("yasql", table))?;

        for (label, cols) in &groups {
            let mut seen: HashMap<Vec<KeyPart>, RowId> = HashMap::new();
            for (id, row) in &t.rows {
                if skip.contains(id) {
                    continue;
                }
                if let Some(k) = unique_key(row, cols) {
                    seen.entry(k).or_insert(*id);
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
    ) -> SqlResult<(Vec<(RowId, Vec<Value>)>, BTreeSet<RowId>)> {
        let t = self.table(table)?;
        let mut out = Vec::with_capacity(changes.len());
        let mut skip = BTreeSet::new();
        for (id, patch) in changes {
            if let Some(row) = t.rows.get(id) {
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

    pub fn update(
        &mut self,
        table: &str,
        changes: &[(RowId, Vec<(usize, Value)>)],
    ) -> SqlResult<u64> {
        let k = key(table);
        let schema = self
            .schema(table)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let (candidates, skip) = self.update_candidates(table, changes)?;
        if candidates.is_empty() {
            return Ok(0);
        }
        let refs: Vec<(RowId, &[Value])> = candidates
            .iter()
            .map(|(id, row)| (*id, row.as_slice()))
            .collect();
        self.check_unique(table, &schema, &refs, &skip)?;

        let groups = schema.unique_groups();
        let mut stale: Vec<(usize, Vec<KeyPart>)> = Vec::new();
        let mut fresh: Vec<(usize, Vec<KeyPart>, RowId)> = Vec::new();
        for (id, new_row) in &candidates {
            if let Some(old) = self.table(table)?.rows.get(id) {
                for (gi, (_, cols)) in groups.iter().enumerate() {
                    if let Some(k) = unique_key(old, cols) {
                        stale.push((gi, k));
                    }
                    if let Some(k) = unique_key(new_row, cols) {
                        fresh.push((gi, k, *id));
                    }
                }
            }
        }

        let mut affected = 0u64;
        {
            let t = self
                .tables
                .get_mut(&k)
                .ok_or_else(|| table_not_found("yasql", table))?;
            for (id, new_row) in candidates {
                if let Some(slot) = t.rows.get_mut(&id) {
                    *slot = new_row;
                    affected += 1;
                }
            }
        }

        if let Some(index) = self.indexes.get_mut(&k) {
            for (gi, key) in &stale {
                if let Some(map) = index.groups.get_mut(*gi) {
                    map.remove(key);
                }
                if key.len() == 1 {
                    if let Some(map) = index.ranges.get_mut(*gi) {
                        map.remove(&key[0]);
                    }
                }
            }
            for (gi, key, id) in fresh {
                if key.len() == 1 {
                    if let Some(map) = index.ranges.get_mut(gi) {
                        map.insert(key[0].clone(), id);
                    }
                }
                if let Some(map) = index.groups.get_mut(gi) {
                    map.insert(key, id);
                }
            }
        }
        Ok(affected)
    }

    pub fn delete(&mut self, table: &str, ids: &[RowId]) -> SqlResult<u64> {
        let k = key(table);
        let t = self
            .tables
            .get_mut(&k)
            .ok_or_else(|| table_not_found("yasql", table))?;
        let groups = t.schema.unique_groups();
        let mut removed: Vec<(usize, Vec<KeyPart>)> = Vec::new();
        let mut affected = 0u64;
        for id in ids {
            if let Some(row) = t.rows.remove(id) {
                for (gi, (_, cols)) in groups.iter().enumerate() {
                    if let Some(key) = unique_key(&row, cols) {
                        removed.push((gi, key));
                    }
                }
                affected += 1;
            }
        }
        if let Some(index) = self.indexes.get_mut(&k) {
            for (gi, key) in removed {
                if key.len() == 1 {
                    if let Some(map) = index.ranges.get_mut(gi) {
                        map.remove(&key[0]);
                    }
                }
                if let Some(map) = index.groups.get_mut(gi) {
                    map.remove(&key);
                }
            }
        }
        Ok(affected)
    }

    pub fn allocate_auto_ids(&mut self, table: &str, count: usize) -> SqlResult<Vec<i64>> {
        let t = self
            .tables
            .get_mut(&key(table))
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
            .get_mut(&key(table))
            .ok_or_else(|| table_not_found("yasql", table))?;
        let end = first.saturating_add(count as i64);
        if end > t.next_auto {
            t.next_auto = end;
        }
        Ok(())
    }

    pub fn auto_counter(&self, table: &str) -> Option<i64> {
        self.tables.get(&key(table)).map(|t| t.next_auto)
    }

    pub fn next_row_id(&self, table: &str) -> Option<RowId> {
        self.tables.get(&key(table)).map(|t| t.next_row_id)
    }

    pub fn row_counts(&self) -> (u64, u64, u64) {
        let mut tables = 0u64;
        let mut rows = 0u64;
        let mut bytes = 0u64;
        for t in self.tables.values() {
            tables += 1;
            rows += t.rows.len() as u64;
            bytes += t.rows.len() as u64 * t.schema.row_width() as u64;
        }
        (tables, rows, bytes)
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
