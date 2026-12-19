use super::*;
use super::record::*;
use super::engine_core::*;
use super::commit::*;
use super::persist::*;

impl FastWalStorage {
    pub fn open(dir: &Path) -> io::Result<FastWalStorage> {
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
        let gate_enabled = std::env::var("YASQL_READ_GATE")
            .map(|v| v != "0")
            .unwrap_or(false);
        let reader_gate = Arc::new(yasql_storage_api::ReaderGate::new());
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
            .truncate(false)
            .read(true)
            .write(true)
            .open(&wal_path)?;
        // Trim any garbage after the valid prefix and preallocate a sparse
        // zero tail so appends do not grow the file (and therefore do not
        // force metadata journal commits on every fdatasync).
        let cap = wal_cap_for(good_len as u64);
        preallocate_zeroed(&file, good_len as u64, cap)?;
        let o_dsync = std::env::var("YASQL_O_DSYNC")
            .map(|v| v != "0")
            .unwrap_or(false);
        let file = if o_dsync {
            use std::os::unix::fs::OpenOptionsExt;
            match OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(0o10000)
                .open(&wal_path)
            {
                Ok(f) => f,
                Err(_) => file,
            }
        } else {
            file
        };
        let dsync = o_dsync;

        let shard_count: usize = std::env::var("YASQL_WAL_SHARDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (1..=9).contains(n))
            .unwrap_or(1);
        let extra_count = shard_count - 1;
        let mut extra_wals: Vec<WalFile> = Vec::with_capacity(extra_count);
        for idx in 0..extra_count {
            let wal_path = dir.join(format!("wal-{}.log", idx + 1));
            let bytes = fs::read(&wal_path).unwrap_or_default();
            let (records, good_len) = parse_frames(&bytes);
            for rec in &records {
                replay_or_fail(&mut state, rec)?;
            }
            if good_len < bytes.len() {
                let truncate_handle = OpenOptions::new().write(true).open(&wal_path)?;
                truncate_handle.set_len(good_len as u64)?;
                truncate_handle.sync_all()?;
            }
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&wal_path)?;
            let cap = wal_cap_for(good_len as u64);
            preallocate_zeroed(&file, good_len as u64, cap)?;
            extra_wals.push(WalFile {
                file,
                gate: None,
                dsync,
                len: good_len as u64,
                cap,
                syncs: 0,
                records: records.len() as u64,
            });
        }
        let mut fast_shards: Vec<Arc<FastShard>> = Vec::with_capacity(extra_count);
        for wal in extra_wals {
            fast_shards.push(Arc::new(FastShard {
                writer_count: std::sync::atomic::AtomicUsize::new(0),
                wal: Mutex::new(wal),
                commit: Mutex::new(CommitState {
                    jobs: Vec::new(),
                    results: HashMap::new(),
                    inflight: 0,
                    closed: false,
                    next_id: 1,
                    waiting_empty: false,
                    waiting_batch: false,
                    want_full: false,
                    first_job_at: None,
                }),
                applier_cv: std::sync::Condvar::new(),
                result_cv: std::sync::Condvar::new(),
                applier: Mutex::new(None),
            }));
        }
        static NEXT_STORAGE_ID: AtomicU64 = AtomicU64::new(1);
        let storage_id = NEXT_STORAGE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let max_ts = state.current_ts();
        let state_has_views = !state.views.is_empty();
        let meta_map = build_meta_map(&state);
        let group_target: usize = std::env::var("YASQL_GROUP_TARGET")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);
        let group_window_us: u64 = std::env::var("YASQL_GROUP_WINDOW_US")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4000);
        let group_probe_us: u64 = std::env::var("YASQL_GROUP_PROBE_US")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(300);
        let max_row = state
            .tables
            .values()
            .filter_map(|t| t.rows.keys().next_back().copied())
            .max()
            .unwrap_or(0);
        let ack_queue = Arc::new(AckQueue::new());
        let ack_workers: usize = std::env::var("YASQL_ACK_WORKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        let available_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let affinity_disabled = std::env::var("YASQL_AFFINITY")
            .map(|v| v == "0")
            .unwrap_or(false);
        let applier_cpu: Option<usize> = if affinity_disabled {
            None
        } else {
            match std::env::var("YASQL_APPLIER_CPU") {
                Ok(v) => v.parse().ok(),
                Err(_) if available_cpus >= 2 => Some(0),
                Err(_) => None,
            }
        };
        let ack_cpus: Vec<usize> = if affinity_disabled {
            Vec::new()
        } else {
            match std::env::var("YASQL_ACK_CPUS") {
                Ok(v) => parse_cpu_list(&v),
                Err(_) if available_cpus >= 2 => vec![0, 1],
                Err(_) => Vec::new(),
            }
        };
        let inner = Arc::new(Inner {
            id: storage_id,
            fast_shards: fast_shards.clone(),
            barrier: RwLock::new(()),
            sharded_writes: AtomicBool::new(false),
            state: RwLock::new(state),
            reader_gate: reader_gate.clone(),
            wal: Mutex::new(WalFile {
                file,
                gate: if gate_enabled && extra_count == 0 {
                    Some(reader_gate.clone())
                } else {
                    None
                },
                dsync,
                len: good_len as u64,
                cap,
                syncs: 0,
                records: snapshot_records + records.len() as u64,
            }),
            scanned: AtomicU64::new(0),
            dir: dir.to_path_buf(),
            locks: LockManager::new(),
            commit: Mutex::new(CommitState {
                jobs: Vec::new(),
                results: HashMap::new(),
                inflight: 0,
                closed: false,
                next_id: 1,
                waiting_empty: false,
                waiting_batch: false,
                want_full: false,
                first_job_at: None,
            }),
            applier_cv: std::sync::Condvar::new(),
            result_cv: std::sync::Condvar::new(),
            applier: Mutex::new(None),
            ack_queue: ack_queue.clone(),
            ack_threads: Mutex::new(Vec::new()),
            next_row: AtomicU64::new(max_row + 1),
            auto_allocs: RwLock::new(HashMap::new()),
            wal_batches: AtomicU64::new(0),
            commit_ts: AtomicU64::new(max_ts),
            has_views: AtomicBool::new(state_has_views),
            meta_version: AtomicU64::new(1),
            meta: RwLock::new(meta_map),
            group_target,
            group_window_us,
            group_probe_us,
        });

        let applier_inner = inner.clone();
        let handle = std::thread::Builder::new()
            .name("yasql-fast-wal".to_string())
            .spawn(move || {
                if let Some(cpu) = applier_cpu {
                    pin_current_thread(cpu);
                }
                applier_loop(&applier_inner);
            })?;
        *inner.applier.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        for shard in &fast_shards {
            let applier_inner = inner.clone();
            let applier_shard = shard.clone();
            let handle = std::thread::Builder::new()
                .name("yasql-fast-wal-shard".to_string())
                .spawn(move || fast_shard_loop(&applier_inner, &applier_shard))?;
            *shard.applier.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        }
        let mut handles = Vec::with_capacity(ack_workers.max(1));
        for i in 0..ack_workers.max(1) {
            let q = ack_queue.clone();
            let cpu = if ack_cpus.is_empty() {
                None
            } else {
                Some(ack_cpus[i % ack_cpus.len()])
            };
            let handle = std::thread::Builder::new()
                .name(format!("yasql-fast-ack-{}", i))
                .spawn(move || {
                    if let Some(cpu) = cpu {
                        pin_current_thread(cpu);
                    }
                    boost_current_thread();
                    while let Some((cb, res)) = q.pop_task() {
                        cb(res);
                        q.complete_task();
                    }
                })?;
            handles.push(handle);
        }
        *inner
            .ack_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = handles;
        Ok(FastWalStorage { inner })
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn wal_len(&self) -> u64 {
        let mut total = self
            .inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len;
        for shard in &self.inner.fast_shards {
            total += shard
                .wal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len;
        }
        total
    }

    pub fn sync_count(&self) -> u64 {
        let mut total = self
            .inner
            .wal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .syncs;
        for shard in &self.inner.fast_shards {
            total += shard
                .wal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .syncs;
        }
        total
    }

    pub(super) fn submit_op(&self, rec: WalRecord) -> SqlResult<u64> {
        match submit_job(&self.inner, JobBody::Prepared(rec), JobPayload::Unit)? {
            OkVal::Count(n) => Ok(n),
            _ => Ok(0),
        }
    }

    pub(super) fn reserve_row_ids(&self, table: &str, count: usize) -> SqlResult<Vec<RowId>> {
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

    pub(super) fn prepare_insert_auto_record(
        &self,
        table: &str,
        rows: Vec<Vec<Value>>,
        auto_col: usize,
    ) -> SqlResult<(WalRecord, InsertOutcome)> {
        let count = rows.len();
        let mut rows = rows;
        let counter = self.auto_ref(table)?;
        let mut auto_ids = Vec::with_capacity(rows.len());
        for r in rows.iter_mut() {
            if yasql_storage_api::needs_auto_value(r.get(auto_col)) {
                let id = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(slot) = r.get_mut(auto_col) {
                    *slot = Value::Int(id);
                }
                auto_ids.push(id);
            } else {
                let val = r.get(auto_col).and_then(yasql_storage_api::value_i64).unwrap_or(0);
                if val >= 0 {
                    counter.fetch_max(
                        val.saturating_add(1),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                auto_ids.push(val);
            }
        }
        let start = self
            .inner
            .next_row
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        let ids: Vec<RowId> = (start..start + count as u64).collect();
        let with_ids: Vec<(RowId, Vec<Value>)> = ids.iter().copied().zip(rows).collect();
        let outcome = InsertOutcome {
            row_ids: ids,
            auto_ids,
        };
        let rec = WalRecord::Insert {
            table: table.to_string(),
            rows: with_ids,
        };
        Ok((rec, outcome))
    }

    #[allow(dead_code)]
    pub(super) fn initial_auto(&self, table: &str) -> SqlResult<i64> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
            .ok_or_else(|| err_table_missing(table))
    }

    pub(super) fn meta_for(&self, table: &str) -> Option<Arc<TableMeta>> {
        let ver = self
            .inner
            .meta_version
            .load(std::sync::atomic::Ordering::Relaxed);
        let kc = crate::fast_state::table_key(table);
        let k = kc.as_ref();
        let cached = META_TL.with(|c| {
            let mut c = c.borrow_mut();
            if c.0 != ver {
                c.0 = ver;
                c.1.clear();
            }
            c.1.get(k).cloned()
        });
        if cached.is_some() {
            return cached;
        }
        let looked = self
            .inner
            .meta
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(k)
            .cloned();
        if let Some(m) = &looked {
            let key = k.to_string();
            META_TL.with(|c| {
                c.borrow_mut().1.insert(key, m.clone());
            });
        }
        looked
    }

    pub(super) fn auto_ref(&self, table: &str) -> SqlResult<Arc<AtomicI64>> {
        let ver = self
            .inner
            .meta_version
            .load(std::sync::atomic::Ordering::Relaxed);
        let kc = crate::fast_state::table_key(table);
        let k = kc.as_ref();
        if let Some(hit) = AUTO_LAST_TL.with(|c| {
            c.borrow()
                .as_ref()
                .filter(|(v, name, _)| *v == ver && name == k)
                .map(|(_, _, counter)| counter.clone())
        }) {
            return Ok(hit);
        }
        let cached = AUTO_TL.with(|c| {
            let mut c = c.borrow_mut();
            if c.0 != ver {
                c.0 = ver;
                c.1.clear();
            }
            c.1.get(k).cloned()
        });
        if let Some(cur) = cached {
            AUTO_LAST_TL.with(|c| {
                *c.borrow_mut() = Some((ver, k.to_string(), cur.clone()));
            });
            return Ok(cur);
        }
        let counter = self.auto_ref_slow(table)?;
        AUTO_TL.with(|c| {
            let mut c = c.borrow_mut();
            c.0 = ver;
            c.1.insert(k.to_string(), counter.clone());
        });
        AUTO_LAST_TL.with(|c| {
            *c.borrow_mut() = Some((ver, k.to_string(), counter.clone()));
        });
        Ok(counter)
    }

    /// Allocate the next auto-increment value without cloning the shared
    /// counter Arc on the hot path.
    pub(super) fn next_auto(&self, table: &str) -> SqlResult<i64> {
        let ver = self
            .inner
            .meta_version
            .load(std::sync::atomic::Ordering::Relaxed);
        let kc = crate::fast_state::table_key(table);
        let k = kc.as_ref();
        let hit = AUTO_LAST_TL.with(|c| {
            let b = c.borrow();
            if let Some((v, name, counter)) = b.as_ref() {
                if *v == ver && name == k {
                    return Some(counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                }
            }
            None
        });
        if let Some(id) = hit {
            return Ok(id);
        }
        let counter = self.auto_ref(table)?;
        Ok(counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    pub(super) fn auto_ref_slow(&self, table: &str) -> SqlResult<Arc<AtomicI64>> {
        if let Some(cur) = self
            .inner
            .auto_allocs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(table)
        {
            return Ok(cur.clone());
        }
        let initial = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
            .ok_or_else(|| err_table_missing(table))?;
        let mut map = self
            .inner
            .auto_allocs
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = map.get(table) {
            return Ok(cur.clone());
        }
        let counter = Arc::new(AtomicI64::new(initial));
        map.insert(table.to_string(), counter.clone());
        Ok(counter)
    }

    pub(super) fn prepare_insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<(WalRecord, InsertOutcome)> {
        let schema = self
            .inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .schema(table)
            .ok_or_else(|| err_table_missing(table))?;
        let ids = self.reserve_row_ids(table, rows.len())?;
        if let Some(ai) = schema.auto_increment_column() {
            let counter = self.auto_ref(table)?;
            for r in &rows {
                if let Some(n) = r.get(ai).and_then(yasql_storage_api::value_i64) {
                    counter.fetch_max(
                        n.saturating_add(1),
                        std::sync::atomic::Ordering::Relaxed,
                    );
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

impl Drop for FastWalStorage {
    fn drop(&mut self) {
        for shard in &self.inner.fast_shards {
            let mut cs = shard.commit.lock().unwrap_or_else(|e| e.into_inner());
            cs.closed = true;
            shard.applier_cv.notify_all();
            shard.result_cv.notify_all();
            while cs.inflight > 0 || !cs.jobs.is_empty() {
                let (g, _) = shard
                    .result_cv
                    .wait_timeout(cs, std::time::Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
                cs = g;
            }
            if let Some(handle) = shard
                .applier
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = handle.join();
            }
        }
        let mut cs = self
            .inner
            .commit
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cs.closed = true;
        self.inner.applier_cv.notify_all();
        self.inner.result_cv.notify_all();
        while cs.inflight > 0 || !cs.jobs.is_empty() {
            let (g, _) = self
                .inner
                .result_cv
                .wait_timeout(cs, std::time::Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner());
            cs = g;
        }
        drop(cs);
        if let Some(handle) = self
            .inner
            .applier
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        self.inner.ack_queue.close();
        let handles = std::mem::take(
            &mut *self
                .inner
                .ack_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for handle in handles {
            let _ = handle.join();
        }
        let _ = do_checkpoint(&self.inner);
    }
}
