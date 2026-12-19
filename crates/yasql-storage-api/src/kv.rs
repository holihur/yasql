//! Generic binary-safe key/value persistence built only on the [`Storage`]
//! row interface. Redis uses this abstraction instead of touching WAL-specific
//! internals, so `memory`, `wal` and `wal-fast` share identical behavior.
//!
//! Values are opaque bytes with optional absolute millisecond expiry metadata;
//! Redis type encoding and TTL policy stay above this layer. All mutations go
//! through the storage engine's transaction commit path (`commit_txn`), which
//! gives atomic multi-key batches and WAL replay across engines.

use std::collections::BTreeMap;

use super::{RowId, Storage, StoredRow, TableCommit, TableSchema};
use yasql_core::types::{Column, DataType, MysqlError, SqlResult, Value};

/// Hidden table holding namespaced key/value rows. Columns: `ns` (u32 db),
/// `k` (binary key), `v` (opaque value bytes), `exp` (absolute ms or NULL).
pub const KV_STORAGE_TABLE: &str = "yasql.__yasql_kv_v2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvEntry {
    pub value: Vec<u8>,
    pub expire_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvRecord {
    pub key: Vec<u8>,
    pub entry: KvEntry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvScanPage {
    /// Next cursor; `0` means the scan completed.
    pub cursor: u64,
    pub records: Vec<KvRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvCondition {
    Always,
    IfAbsent,
    IfPresent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KvBatchOp {
    Put {
        namespace: u32,
        key: Vec<u8>,
        value: Vec<u8>,
        expire_at_ms: Option<i64>,
        condition: KvCondition,
    },
    Del {
        namespace: u32,
        key: Vec<u8>,
    },
}

fn kv_schema() -> TableSchema {
    let mut ns = Column::new("ns", DataType::BigInt);
    ns.primary_key = true;
    ns.nullable = false;
    let mut k = Column::new("k", DataType::Blob);
    k.primary_key = true;
    k.nullable = false;
    let v = Column::new("v", DataType::Blob);
    let mut exp = Column::new("exp", DataType::BigInt);
    exp.nullable = true;
    TableSchema::new(KV_STORAGE_TABLE, vec![ns, k, v, exp])
}

fn bytes_of(v: Option<&Value>) -> Vec<u8> {
    match v {
        Some(Value::Bytes(b)) => b.clone(),
        Some(Value::Str(s)) => s.as_bytes().to_vec(),
        Some(Value::Int(n)) => n.to_string().into_bytes(),
        _ => Vec::new(),
    }
}

fn exp_of(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Int(n)) => Some(*n),
        _ => None,
    }
}

fn exp_value(exp: Option<i64>) -> Value {
    exp.map(Value::Int).unwrap_or(Value::Null)
}

fn row_parts(row: &StoredRow) -> Option<(u32, Vec<u8>, KvEntry)> {
    let ns = match row.values.first()? {
        Value::Int(n) => *n as u32,
        _ => return None,
    };
    let key = bytes_of(row.values.get(1));
    let entry = KvEntry {
        value: bytes_of(row.values.get(2)),
        expire_at_ms: exp_of(row.values.get(3)),
    };
    Some((ns, key, entry))
}

#[derive(Clone)]
struct KvWork {
    id: Option<RowId>,
    orig_exists: bool,
    exists: bool,
    value: Vec<u8>,
    exp: Option<i64>,
    orig_value: Vec<u8>,
    orig_exp: Option<i64>,
}

fn load_work(storage: &(impl Storage + ?Sized), namespace: u32, key: &[u8]) -> SqlResult<KvWork> {
    let loaded = load_entry(storage, namespace, key)?;
    let orig_exists = loaded.is_some();
    let id = loaded.as_ref().map(|(id, _)| *id);
    let (orig_value, orig_exp) = match loaded {
        Some((_, e)) => (e.value.clone(), e.expire_at_ms),
        None => (Vec::new(), None),
    };
    Ok(KvWork {
        id,
        orig_exists,
        exists: orig_exists,
        value: orig_value.clone(),
        exp: orig_exp,
        orig_value,
        orig_exp,
    })
}

/// The generic KV interface available on every [`Storage`] implementation.
pub trait KvStorage: Storage {
    fn kv_ensure_table(&self) -> SqlResult<()>;
    fn kv_get(&self, namespace: u32, key: &[u8]) -> SqlResult<Option<KvEntry>>;
    fn kv_set(
        &self,
        namespace: u32,
        key: &[u8],
        value: &[u8],
        expire_at_ms: Option<i64>,
    ) -> SqlResult<bool>;
    fn kv_delete(&self, namespace: u32, key: &[u8]) -> SqlResult<bool>;
    fn kv_apply(&self, ops: &[KvBatchOp]) -> SqlResult<Vec<bool>>;
    fn kv_all(&self, namespace: u32) -> SqlResult<Vec<KvRecord>>;
    fn kv_scan(&self, namespace: u32, cursor: u64, count: usize) -> SqlResult<KvScanPage>;
    fn kv_flush(&self, namespace: u32) -> SqlResult<u64>;
    fn kv_clear(&self) -> SqlResult<u64>;
    fn kv_purge_expired(&self, now_ms: i64) -> SqlResult<u64>;
    /// Capture a namespace checkpoint (generic savepoint primitive).
    fn kv_savepoint(&self, namespace: u32) -> SqlResult<Vec<KvRecord>> {
        self.kv_all(namespace)
    }
    /// Atomically restore a namespace checkpoint in one storage batch.
    fn kv_restore_savepoint(&self, namespace: u32, records: &[KvRecord]) -> SqlResult<()> {
        let current = self.kv_all(namespace)?;
        let mut ops = Vec::new();
        for r in current {
            ops.push(KvBatchOp::Del { namespace, key: r.key });
        }
        for r in records {
            ops.push(KvBatchOp::Put {
                namespace,
                key: r.key.clone(),
                value: r.entry.value.clone(),
                expire_at_ms: r.entry.expire_at_ms,
                condition: KvCondition::Always,
            });
        }
        if !ops.is_empty() { self.kv_apply(&ops)?; }
        Ok(())
    }
}

fn kv_err(msg: impl Into<String>) -> MysqlError {
    MysqlError::new(1105, "HY000", msg)
}

fn load_entry(storage: &(impl Storage + ?Sized), namespace: u32, key: &[u8]) -> SqlResult<Option<(RowId, KvEntry)>> {
    let Some(id) = storage.lookup_unique(
        KV_STORAGE_TABLE,
        &[0, 1],
        &[Value::Int(namespace as i64), Value::Bytes(key.to_vec())],
    )? else {
        return Ok(None);
    };
    let Some(row) = storage.get_row(KV_STORAGE_TABLE, id)? else {
        return Ok(None);
    };
    let Some((_, _, entry)) = row_parts(&row) else {
        return Err(kv_err("ERR corrupted KV storage row"));
    };
    Ok(Some((id, entry)))
}

impl<T: Storage + ?Sized> KvStorage for T {
    fn kv_ensure_table(&self) -> SqlResult<()> {
        if self.schema(KV_STORAGE_TABLE).is_some() {
            return Ok(());
        }
        match self.create_table(kv_schema()) {
            Ok(()) => Ok(()),
            Err(_) if self.schema(KV_STORAGE_TABLE).is_some() => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn kv_get(&self, namespace: u32, key: &[u8]) -> SqlResult<Option<KvEntry>> {
        if self.schema(KV_STORAGE_TABLE).is_none() {
            return Ok(None);
        }
        Ok(load_entry(self, namespace, key)?.map(|(_, e)| e))
    }

    fn kv_set(
        &self,
        namespace: u32,
        key: &[u8],
        value: &[u8],
        expire_at_ms: Option<i64>,
    ) -> SqlResult<bool> {
        let out = self.kv_apply(&[KvBatchOp::Put {
            namespace,
            key: key.to_vec(),
            value: value.to_vec(),
            expire_at_ms,
            condition: KvCondition::Always,
        }])?;
        Ok(out.first().copied().unwrap_or(false))
    }

    fn kv_delete(&self, namespace: u32, key: &[u8]) -> SqlResult<bool> {
        let out = self.kv_apply(&[KvBatchOp::Del {
            namespace,
            key: key.to_vec(),
        }])?;
        Ok(out.first().copied().unwrap_or(false))
    }

    fn kv_apply(&self, ops: &[KvBatchOp]) -> SqlResult<Vec<bool>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        self.kv_ensure_table()?;
        let mut works: BTreeMap<(u32, Vec<u8>), KvWork> = BTreeMap::new();
        let mut results = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                KvBatchOp::Put { namespace, key, value, expire_at_ms, condition } => {
                    let slot = (*namespace, key.clone());
                    if !works.contains_key(&slot) {
                        let w = load_work(self, *namespace, key)?;
                        works.insert(slot.clone(), w);
                    }
                    let w = works.get_mut(&slot).expect("work entry inserted");
                    let ok = match condition {
                        KvCondition::Always => true,
                        KvCondition::IfAbsent => !w.exists,
                        KvCondition::IfPresent => w.exists,
                    };
                    if ok {
                        w.exists = true;
                        w.value = value.clone();
                        w.exp = *expire_at_ms;
                    }
                    results.push(ok);
                }
                KvBatchOp::Del { namespace, key } => {
                    let slot = (*namespace, key.clone());
                    if !works.contains_key(&slot) {
                        let w = load_work(self, *namespace, key)?;
                        works.insert(slot.clone(), w);
                    }
                    let w = works.get_mut(&slot).expect("work entry inserted");
                    let existed = w.exists;
                    if existed {
                        w.exists = false;
                        w.value.clear();
                        w.exp = None;
                    }
                    results.push(existed);
                }
            }
        }

        let new_count = works.values().filter(|w| !w.orig_exists && w.exists).count();
        let new_ids = if new_count > 0 {
            self.allocate_row_ids(KV_STORAGE_TABLE, new_count)?
        } else {
            Vec::new()
        };
        let mut insert = Vec::new();
        let mut update = Vec::new();
        let mut delete = Vec::new();
        let mut next_new = 0usize;
        for ((namespace, key), w) in &works {
            match (w.orig_exists, w.exists) {
                (false, false) => {}
                (false, true) => {
                    let id = *new_ids
                        .get(next_new)
                        .ok_or_else(|| kv_err("ERR KV row id allocator returned too few ids"))?;
                    next_new += 1;
                    insert.push((
                        id,
                        vec![
                            Value::Int(*namespace as i64),
                            Value::Bytes(key.clone()),
                            Value::Bytes(w.value.clone()),
                            exp_value(w.exp),
                        ],
                    ));
                }
                (true, false) => {
                    if let Some(id) = w.id {
                        delete.push(id);
                    }
                }
                (true, true) => {
                    if w.value != w.orig_value || w.exp != w.orig_exp {
                        if let Some(id) = w.id {
                            update.push((
                                id,
                                vec![
                                    (2, Value::Bytes(w.value.clone())),
                                    (3, exp_value(w.exp)),
                                ],
                            ));
                        }
                    }
                }
            }
        }
        if insert.is_empty() && update.is_empty() && delete.is_empty() {
            return Ok(results);
        }
        let schema = self
            .schema(KV_STORAGE_TABLE)
            .ok_or_else(|| kv_err(format!("ERR missing KV table {}", KV_STORAGE_TABLE)))?;
        let commit = TableCommit {
            schema,
            create: false,
            drop: false,
            insert,
            update,
            delete,
        };
        let snapshot = self.current_ts();
        self.commit_txn(std::slice::from_ref(&commit), snapshot)?;
        Ok(results)
    }

    fn kv_all(&self, namespace: u32) -> SqlResult<Vec<KvRecord>> {
        if self.schema(KV_STORAGE_TABLE).is_none() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for row in self.scan(KV_STORAGE_TABLE)? {
            let Some((ns, key, entry)) = row_parts(&row) else {
                continue;
            };
            if ns == namespace {
                out.push(KvRecord { key, entry });
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    fn kv_scan(&self, namespace: u32, cursor: u64, count: usize) -> SqlResult<KvScanPage> {
        if self.schema(KV_STORAGE_TABLE).is_none() {
            return Ok(KvScanPage { cursor: 0, records: Vec::new() });
        }
        let take = count.max(1);
        let mut start = if cursor == 0 { 1 } else { cursor };
        let chunk = (take * 2).max(32);
        let mut records = Vec::new();
        loop {
            let rows = self.scan_from(KV_STORAGE_TABLE, start, chunk)?;
            if rows.is_empty() {
                return Ok(KvScanPage { cursor: 0, records });
            }
            let full = rows.len() >= chunk;
            let last_id = rows.last().map(|r| r.id).unwrap_or(start);
            for row in rows {
                if let Some((ns, key, entry)) = row_parts(&row) {
                    if ns == namespace {
                        records.push(KvRecord { key, entry });
                        if records.len() >= take {
                            let next = if !full && row.id == last_id { 0 } else { row.id.saturating_add(1) };
                            return Ok(KvScanPage { cursor: next, records });
                        }
                    }
                }
            }
            if !full {
                return Ok(KvScanPage { cursor: 0, records });
            }
            start = last_id.saturating_add(1);
        }
    }

    fn kv_flush(&self, namespace: u32) -> SqlResult<u64> {
        if self.schema(KV_STORAGE_TABLE).is_none() {
            return Ok(0);
        }
        let ids: Vec<RowId> = self
            .scan(KV_STORAGE_TABLE)?
            .into_iter()
            .filter(|row| matches!(row.values.first(), Some(Value::Int(n)) if *n as u32 == namespace))
            .map(|row| row.id)
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        self.delete(KV_STORAGE_TABLE, &ids)
    }

    fn kv_clear(&self) -> SqlResult<u64> {
        if self.schema(KV_STORAGE_TABLE).is_none() {
            return Ok(0);
        }
        let ids: Vec<RowId> = self.scan(KV_STORAGE_TABLE)?.into_iter().map(|row| row.id).collect();
        if ids.is_empty() {
            return Ok(0);
        }
        self.delete(KV_STORAGE_TABLE, &ids)
    }

    fn kv_purge_expired(&self, now_ms: i64) -> SqlResult<u64> {
        if self.schema(KV_STORAGE_TABLE).is_none() {
            return Ok(0);
        }
        let ids: Vec<RowId> = self
            .scan(KV_STORAGE_TABLE)?
            .into_iter()
            .filter(|row| matches!(row.values.get(3), Some(Value::Int(exp)) if *exp <= now_ms))
            .map(|row| row.id)
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        self.delete(KV_STORAGE_TABLE, &ids)
    }
}

/// Shared engine-independent conformance for the generic KV storage API.
pub fn run_kv_conformance(storage: &(impl Storage + ?Sized)) {
    storage.kv_ensure_table().expect("ensure KV table");
    assert_eq!(storage.kv_get(0, b"missing").unwrap(), None);

    assert!(storage.kv_set(0, b"alpha", b"one", Some(1_000_000)).unwrap());
    assert_eq!(
        storage.kv_get(0, b"alpha").unwrap(),
        Some(KvEntry { value: b"one".to_vec(), expire_at_ms: Some(1_000_000) })
    );
    assert!(storage.kv_set(0, b"alpha", b"two", None).unwrap());
    assert_eq!(
        storage.kv_get(0, b"alpha").unwrap(),
        Some(KvEntry { value: b"two".to_vec(), expire_at_ms: None })
    );
    assert_eq!(storage.kv_get(1, b"alpha").unwrap(), None, "namespaces isolate keys");

    // Binary keys/values are preserved byte-for-byte.
    let bin_key = b"k\x00\xff".to_vec();
    let bin_val = vec![0, 1, 2, 255];
    assert!(storage.kv_set(1, &bin_key, &bin_val, None).unwrap());
    assert_eq!(storage.kv_get(1, &bin_key).unwrap().unwrap().value, bin_val);

    // Conditional and multi-key atomic batches.
    let results = storage
        .kv_apply(&[
            KvBatchOp::Put {
                namespace: 0,
                key: b"alpha".to_vec(),
                value: b"nope".to_vec(),
                expire_at_ms: None,
                condition: KvCondition::IfAbsent,
            },
            KvBatchOp::Put {
                namespace: 0,
                key: b"beta".to_vec(),
                value: b"present-nope".to_vec(),
                expire_at_ms: None,
                condition: KvCondition::IfPresent,
            },
            KvBatchOp::Put {
                namespace: 0,
                key: b"beta".to_vec(),
                value: b"two".to_vec(),
                expire_at_ms: Some(2_000),
                condition: KvCondition::IfAbsent,
            },
            KvBatchOp::Del { namespace: 0, key: b"alpha".to_vec() },
            KvBatchOp::Del { namespace: 0, key: b"missing".to_vec() },
        ])
        .unwrap();
    assert_eq!(results, vec![false, false, true, true, false]);
    assert_eq!(storage.kv_get(0, b"alpha").unwrap(), None);
    assert_eq!(
        storage.kv_get(0, b"beta").unwrap(),
        Some(KvEntry { value: b"two".to_vec(), expire_at_ms: Some(2_000) })
    );

    // Ordered cursor scan and namespace filtering.
    assert!(storage.kv_set(2, b"c", b"3", None).unwrap());
    assert!(storage.kv_set(2, b"a", b"1", None).unwrap());
    assert!(storage.kv_set(2, b"b", b"2", None).unwrap());
    let mut keys = Vec::new();
    let mut cursor = 0u64;
    for _ in 0..10 {
        let page = storage.kv_scan(2, cursor, 2).unwrap();
        keys.extend(page.records.iter().map(|r| r.key.clone()));
        cursor = page.cursor;
        if cursor == 0 { break; }
    }
    keys.sort();
    assert_eq!(keys, vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);

    // Expiry metadata purge is generic storage cleanup.
    assert!(storage.kv_set(0, b"expired", b"x", Some(100)).unwrap());
    assert!(storage.kv_set(0, b"live", b"y", Some(10_000)).unwrap());
    assert_eq!(storage.kv_purge_expired(500).unwrap(), 1);
    assert_eq!(storage.kv_get(0, b"expired").unwrap(), None);
    assert!(storage.kv_get(0, b"live").unwrap().is_some());

    // Generic transaction/savepoint snapshot and atomic restore.
    assert!(storage.kv_set(3, b"sp", b"before", None).unwrap());
    let snap = storage.kv_savepoint(3).unwrap();
    assert_eq!(storage.kv_all(3).unwrap().len(), 1);
    assert!(storage.kv_set(3, b"sp", b"after", None).unwrap());
    assert!(storage.kv_set(3, b"extra", b"x", None).unwrap());
    storage.kv_restore_savepoint(3, &snap).unwrap();
    let restored = storage.kv_all(3).unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].entry.value, b"before");

    // Flush only target namespace; full clear removes all namespaces.
    assert!(storage.kv_set(0, b"ns0", b"0", None).unwrap());
    assert!(storage.kv_set(1, b"keep", b"1", None).unwrap());
    assert_eq!(storage.kv_flush(0).unwrap(), 3);
    assert_eq!(storage.kv_get(0, b"ns0").unwrap(), None);
    assert!(storage.kv_get(1, b"keep").unwrap().is_some());
    assert!(storage.kv_clear().unwrap() >= 1);
    assert!(storage.kv_all(0).unwrap().is_empty());
    assert!(storage.kv_all(1).unwrap().is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_shape_is_binary_safe_composite_key() {
        let schema = kv_schema();
        assert_eq!(schema.columns.len(), 4);
        assert!(schema.columns[0].primary_key && schema.columns[1].primary_key);
        assert_eq!(schema.columns[1].ty, DataType::Blob);
        assert_eq!(schema.columns[2].ty, DataType::Blob);
    }
}
