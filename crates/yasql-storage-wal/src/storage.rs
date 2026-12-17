use super::*;
use super::engine::*;
use super::replay::*;
use std::fs::{self, OpenOptions};
use std::io;

use std::path::Path;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};
use yasql_storage_api::state::State;
use yasql_storage_api::{
    InsertOutcome, RowId,
};
use yasql_storage_api::locks::LockManager;
use yasql_storage_api::record::{parse_frames, WalRecord};
use yasql_core::types::{SqlResult, Value};

impl WalStorage {
    pub fn open(dir: &Path) -> io::Result<WalStorage> {
        fs::create_dir_all(dir)?;
        let mut state = State::new();

        // 1. snapshot (atomically written, so a torn snapshot means the rename
        //    never happened and the previous snapshot is still in place)
        let snapshot_path = dir.join(SNAPSHOT_NAME);
        let mut snapshot_records = 0u64;
        if snapshot_path.exists() {
            let bytes = fs::read(&snapshot_path)?;
            if bytes.len() >= 16 && &bytes[..8] == SNAPSHOT_MAGIC {
                let saved_ts = u64::from_le_bytes([
                    bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                    bytes[15],
                ]);
                let (records, _) = parse_frames(&bytes[16..]);
                let mut snap_state = State::new_empty();
                for rec in &records {
                    replay_or_fail(&mut snap_state, rec)?;
                }
                if saved_ts > snap_state.commit_ts {
                    snap_state.commit_ts = saved_ts;
                }
                state = snap_state;
                snapshot_records = records.len() as u64;
            }
        }

        // 2. write-ahead log
        let wal_path = dir.join(WAL_NAME);
        let bytes = fs::read(&wal_path).unwrap_or_default();
        let (records, good_len) = parse_frames(&bytes);
        for rec in &records {
            replay_or_fail(&mut state, rec)?;
        }
        if good_len < bytes.len() {
            // a torn tail means the transaction never completed: drop it
            let truncate_handle = OpenOptions::new().write(true).open(&wal_path)?;
            truncate_handle.set_len(good_len as u64)?;
            truncate_handle.sync_all()?;
        }

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&wal_path)?;

        let max_row = state
            .tables
            .values()
            .filter_map(|t| t.rows.keys().next_back().copied())
            .max()
            .unwrap_or(0);
        let inner = Arc::new(Inner {
            state: RwLock::new(state),
            wal: Mutex::new(WalFile {
                file,
                len: good_len as u64,
                syncs: 0,
                records: snapshot_records + records.len() as u64,
            }),
            scanned: AtomicU64::new(0),
            dir: dir.to_path_buf(),
            locks: LockManager::new(),
            queue: Mutex::new(CommitQueue {
                jobs: Vec::new(),
                leader: false,
                inflight: 0,
                closed: false,
            }),
            cv: std::sync::Condvar::new(),
            next_row: AtomicU64::new(max_row + 1),
            auto_allocs: Mutex::new(HashMap::new()),
            wal_batches: AtomicU64::new(0),
        });

        Ok(WalStorage { inner })
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn wal_len(&self) -> u64 {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len
    }

    pub fn sync_count(&self) -> u64 {
        self.inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .syncs
    }

    pub(super)     fn submit_op(&self, rec: WalRecord) -> SqlResult<u64> {
        match submit_job(&self.inner, JobBody::Prepared(rec), JobPayload::Unit)? {
            OkVal::Count(n) => Ok(n),
            _ => Ok(0),
        }
    }

    pub(super)     fn reserve_row_ids(&self, table: &str, count: usize) -> SqlResult<Vec<RowId>> {
        let exists = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .next_row_id(table)
            .is_some();
        if !exists {
            return Err(err_table_missing(table));
        }
        let start = self
            .inner
            .next_row
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        Ok((start..start + count as u64).collect())
    }

    pub(super)     fn initial_auto(&self, table: &str) -> SqlResult<i64> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
            .ok_or_else(|| err_table_missing(table))
    }

    pub(super)     fn prepare_insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<(WalRecord, InsertOutcome)> {
        let schema = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .schema(table)
            .ok_or_else(|| err_table_missing(table))?;
        let ids = self.reserve_row_ids(table, rows.len())?;
        if let Some(ai) = schema.auto_increment_column() {
            let initial = self.initial_auto(table)?;
            let mut map = self
                .inner
                .auto_allocs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur = map.entry(table.to_string()).or_insert(initial);
            for r in &rows {
                if let Some(n) = r.get(ai).and_then(yasql_storage_api::value_i64) {
                    if n >= *cur {
                        *cur = n.saturating_add(1);
                    }
                }
            }
        }
        let with_ids: Vec<(RowId, Vec<Value>)> = ids.iter().copied().zip(rows).collect();
        let outcome = InsertOutcome {
            row_ids: ids,
            auto_ids: Vec::new(),
        };
        Ok((
            WalRecord::Insert {
                table: table.to_string(),
                rows: with_ids,
            },
            outcome,
        ))
    }

    pub fn checkpoint(&self) -> SqlResult<()> {
        let _ = submit_job(&self.inner, JobBody::Checkpoint, JobPayload::Unit)?;
        Ok(())
    }
}

impl Drop for WalStorage {
    fn drop(&mut self) {
        let mut q = self
            .inner
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.inner.cv.notify_all();
        while q.inflight > 0 || q.leader {
            let (g, _) = self
                .inner
                .cv
                .wait_timeout(q, std::time::Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner());
            q = g;
        }
        drop(q);
        let _ = do_checkpoint(&self.inner);
    }
}
