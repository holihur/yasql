use super::*;
use super::record::*;
use super::persist::write_snapshot;
// ---------------------------------------------------------------------------
// engine
// ---------------------------------------------------------------------------

/// Success payload returned for a commit job.
#[derive(Debug, Clone)]
pub(super) enum OkVal {
    Unit,
    Count(u64),
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

pub(super) type AckFn = Box<dyn FnOnce(SqlResult<OkVal>) + Send>;
pub(super) enum Reply {
    Id(u64),
    Callback(AckFn),
}
pub(super) type Outbox = Vec<(Reply, SqlResult<OkVal>)>;

pub(super) enum JobBody {
    /// Prepared mutation record (row ids / auto ids already allocated).
    Prepared(WalRecord),
    /// Prepared auto-increment insert whose row id/auto id were engine-assigned
    /// on a table with no unique constraints besides the auto PK (so batch
    /// uniqueness validation is unnecessary).
    PreparedAutoInsert(WalRecord),
    /// Optimistic UPDATE: conflict check happens in the elected batch leader
    /// against the live state plus any earlier job in the same batch.
    UpdateChecked {
        table: String,
        changes: Vec<(RowId, Vec<(usize, Value)>)>,
        snapshot_ts: u64,
    },
    Increment {
        table: String,
        key_cols: Vec<usize>,
        key_values: Vec<Value>,
        changes: Vec<(usize, i64)>,
    },
    /// Explicit transaction: planned, logged and applied under the batch
    /// leader so first-committer-wins conflict detection sees prior commits.
    Txn {
        commits: Vec<TableCommit>,
        snapshot_ts: u64,
    },
    Checkpoint,
}

pub(super) enum JobPayload {
    Unit,
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

pub(super) struct Job {
    pub(super) id: Reply,
    pub(super) body: JobBody,
    pub(super) payload: JobPayload,
}

pub(super) struct CommitState {
    pub(super) jobs: Vec<Job>,
    pub(super) results: HashMap<u64, SqlResult<OkVal>>,
    pub(super) inflight: usize,
    pub(super) closed: bool,
    pub(super) next_id: u64,
    pub(super) waiting_empty: bool,
    pub(super) waiting_batch: bool,
    pub(super) want_full: bool,
    pub(super) first_job_at: Option<std::time::Instant>,
}

pub(super) fn take_wake(cs: &mut CommitState, target: usize, n: usize) -> bool {
    if n == 1 && cs.waiting_empty && !cs.want_full {
        cs.waiting_empty = false;
        return true;
    }
    if n >= target && (cs.waiting_batch || cs.waiting_empty) {
        cs.waiting_batch = false;
        cs.waiting_empty = false;
        return true;
    }
    false
}

pub(super) struct WalFile {
    pub(super) file: File,
    pub(super) gate: Option<Arc<yasql_storage_api::ReaderGate>>,
    pub(super) dsync: bool,
    pub(super) len: u64,
    /// Preallocated logical file length (sparse tail of zeroes). Appends
    /// overwrite within this allocation, avoiding per-append ext4 metadata
    /// journaling; recovery stops at the first invalid/zero frame.
    pub(super) cap: u64,
    pub(super) syncs: u64,
    pub(super) records: u64,
}

pub(super) const WAL_PREALLOC_MIN: u64 = 1024 * 1024;
pub(super) const WAL_ZERO_CHUNK: usize = 32 * 1024;

pub(super) fn wal_cap_for(len: u64) -> u64 {
    let mut cap = len.max(1).next_power_of_two();
    if cap < WAL_PREALLOC_MIN {
        cap = WAL_PREALLOC_MIN;
    }
    cap
}

/// Extend the WAL file to `to` and write zeroes over `[from, to)` so the
/// following appends overwrite already-materialised ext4 blocks in place
/// instead of allocating new extents on every fdatasync.
pub(super) fn preallocate_zeroed(file: &File, from: u64, to: u64) -> io::Result<()> {
    if to <= from {
        return Ok(());
    }
    file.set_len(to)?;
    let zeros = [0u8; WAL_ZERO_CHUNK];
    let mut pos = from;
    while pos < to {
        let n = ((to - pos) as usize).min(WAL_ZERO_CHUNK);
        file.write_all_at(&zeros[..n], pos)?;
        pos += n as u64;
    }
    Ok(())
}

pub(super) fn wal_write_synced(guard: &mut WalFile, buf: &[u8]) -> SqlResult<()> {
    let end = guard.len + buf.len() as u64;
    if end > guard.cap {
        let new_cap = wal_cap_for(end);
        let from = guard.cap;
        preallocate_zeroed(&guard.file, from, new_cap).map_err(io_err)?;
        guard.cap = new_cap;
    }
    if guard.dsync {
        guard
            .file
            .write_all_at(buf, guard.len)
            .map_err(io_err)?;
    } else {
        guard
            .file
            .write_all_at(buf, guard.len)
            .map_err(io_err)?;
        if let Some(gate) = &guard.gate {
            gate.open();
        }
        let sync_res = guard.file.sync_data();
        if let Some(gate) = &guard.gate {
            gate.close();
        }
        sync_res.map_err(io_err)?;
    }
    guard.len = end;
    guard.syncs += 1;
    guard.records += 1;
    Ok(())
}

pub(super) struct ActiveAckBatch {
    pub(super) callbacks: Vec<Option<(AckFn, SqlResult<OkVal>)>>,
    pub(super) next: usize,
    pub(super) remaining: usize,
}

pub(super) struct AckQueueState {
    pub(super) queue: std::collections::VecDeque<Vec<(AckFn, SqlResult<OkVal>)>>,
    pub(super) active: Option<ActiveAckBatch>,
    pub(super) pending_batches: usize,
    pub(super) closed: bool,
}

pub(super) struct AckQueue {
    pub(super) state: Mutex<AckQueueState>,
    pub(super) work_cv: std::sync::Condvar,
    pub(super) done_cv: std::sync::Condvar,
}

impl AckQueue {
    pub(super) fn new() -> AckQueue {
        AckQueue {
            state: Mutex::new(AckQueueState {
                queue: std::collections::VecDeque::new(),
                active: None,
                pending_batches: 0,
                closed: false,
            }),
            work_cv: std::sync::Condvar::new(),
            done_cv: std::sync::Condvar::new(),
        }
    }

    pub(super) fn push_callbacks(&self, callbacks: Vec<(AckFn, SqlResult<OkVal>)>) {
        if callbacks.is_empty() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.queue.push_back(callbacks);
        st.pending_batches += 1;
        self.work_cv.notify_all();
    }

    pub(super) fn flush(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.pending_batches > 0 {
            st = self.done_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        self.work_cv.notify_all();
        self.done_cv.notify_all();
    }

    pub(super) fn pop_task(&self) -> Option<(AckFn, SqlResult<OkVal>)> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(act) = st.active.as_mut() {
                if act.next < act.callbacks.len() {
                    let idx = act.next;
                    act.next += 1;
                    let (cb, res) = act.callbacks[idx].take().expect("active callback");
                    return Some((cb, res));
                }
                st = self
                    .done_cv
                    .wait(st)
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if let Some(batch) = st.queue.pop_front() {
                if batch.is_empty() {
                    continue;
                }
                let len = batch.len();
                st.active = Some(ActiveAckBatch {
                    callbacks: batch.into_iter().map(Some).collect(),
                    next: 0,
                    remaining: len,
                });
                continue;
            }
            if st.closed {
                return None;
            }
            st = self
                .work_cv
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn complete_task(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut finished = false;
        if let Some(act) = st.active.as_mut() {
            act.remaining = act.remaining.saturating_sub(1);
            if act.remaining == 0 {
                st.active = None;
                st.pending_batches = st.pending_batches.saturating_sub(1);
                finished = true;
            }
        }
        if finished {
            self.done_cv.notify_all();
            self.work_cv.notify_all();
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn pin_current_thread(cpu: usize) {
    if let Ok(link) = std::fs::read_link("/proc/thread-self") {
        if let Some(tid) = link.file_name().and_then(|s| s.to_str()) {
            let _ = std::process::Command::new("taskset")
                .args(["-pc", &cpu.to_string(), tid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn pin_current_thread(cpu: usize) {
    let _ = cpu;
}

pub(super) fn boost_current_thread() {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ENABLED.get_or_init(|| {
        std::env::var("YASQL_RT_BOOST")
            .map(|v| v != "0")
            .unwrap_or(false)
    });
    if !on {
        return;
    }
    if let Ok(link) = std::fs::read_link("/proc/thread-self") {
        if let Some(tid) = link.file_name().and_then(|s| s.to_str()) {
            let _ = std::process::Command::new("chrt")
                .args(["-r", "2", "-p", tid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

pub(super) fn parse_cpu_list(raw: &str) -> Vec<usize> {
    raw.split(',')
        .filter_map(|part| part.trim().parse::<usize>().ok())
        .collect()
}

pub(super) struct FastShard {
    pub(super) writer_count: std::sync::atomic::AtomicUsize,
    pub(super) wal: Mutex<WalFile>,
    pub(super) commit: Mutex<CommitState>,
    pub(super) applier_cv: std::sync::Condvar,
    pub(super) result_cv: std::sync::Condvar,
    pub(super) applier: Mutex<Option<std::thread::JoinHandle<()>>>,
}

pub(super) struct Inner {
    pub(super) id: u64,
    pub(super) fast_shards: Vec<Arc<FastShard>>,
    pub(super) barrier: RwLock<()>,
    pub(super) sharded_writes: AtomicBool,
    pub(super) state: RwLock<State>,
    pub(super) reader_gate: Arc<yasql_storage_api::ReaderGate>,
    pub(super) wal: Mutex<WalFile>,
    pub(super) scanned: AtomicU64,
    pub(super) dir: PathBuf,
    pub(super) locks: LockManager,
    /// Multi-writer group-commit coordinator: writers enqueue prepared jobs;
    /// a dedicated applier thread drains a batch, appends+fsyncs once, applies
    /// in order and delivers results/acks.
    pub(super) commit: Mutex<CommitState>,
    pub(super) applier_cv: std::sync::Condvar,
    pub(super) result_cv: std::sync::Condvar,
    pub(super) applier: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) ack_queue: Arc<AckQueue>,
    pub(super) ack_threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// Global monotonic row-id allocator (row ids are internal identities; a
    /// process-wide counter avoids a global lock on the insert hot path).
    pub(super) next_row: AtomicU64,
    /// Per-table auto-increment reservation table; synchronised to state after
    /// DDL/checkpoint/replay so deleted high ids are not reused.
    pub(super) auto_allocs: RwLock<HashMap<String, Arc<AtomicI64>>>,
    /// Number of group-commit batches (prepared jobs batched together).
    pub(super) wal_batches: AtomicU64,
    /// Cached latest commit timestamp (updated after each applied batch).
    pub(super) commit_ts: AtomicU64,
    /// Metadata cache for lock-free-ish reader access (separate from state lock).
    pub(super) meta: RwLock<HashMap<String, Arc<TableMeta>>>,
    /// True when at least one view exists (updated with the metadata cache).
    pub(super) has_views: AtomicBool,
    /// Bumped whenever table metadata/schema changes (thread-local cache key).
    pub(super) meta_version: AtomicU64,
    pub(super) group_target: usize,
    pub(super) group_window_us: u64,
    pub(super) group_probe_us: u64,
}

pub struct FastWalStorage {
    pub(super) inner: Arc<Inner>,
}

pub(super) fn closed() -> MysqlError {
    MysqlError::new(1105, "HY000", "storage is shutting down")
}

thread_local! {
    static WAL_ENCODE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn append_encoded<F>(wal: &Mutex<WalFile>, count: usize, encode: F) -> SqlResult<()>
where
    F: FnOnce(&mut Vec<u8>),
{
    WAL_ENCODE_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        encode(&mut buf);
        let mut guard = wal.lock().unwrap_or_else(|e| e.into_inner());
        wal_write_synced(&mut guard, &buf)?;
        guard.records += count.saturating_sub(1) as u64;
        Ok(())
    })
}

pub(super) fn append_batch(wal: &Mutex<WalFile>, recs: &[WalRecord]) -> SqlResult<()> {
    append_encoded(wal, recs.len(), |buf| {
        for rec in recs {
            append_frame(buf, rec);
        }
    })
}

pub(super) fn append_batch_refs(wal: &Mutex<WalFile>, recs: &[&WalRecord]) -> SqlResult<()> {
    append_encoded(wal, recs.len(), |buf| {
        for rec in recs {
            append_frame(buf, rec);
        }
    })
}

#[derive(Debug)]
pub(super) struct TableMeta {
    pub(super) schema: Arc<TableSchema>,
    pub(super) row_count: AtomicU64,
    pub(super) needs_implicit: bool,
    pub(super) shardable: bool,
}

pub(super) fn auto_pk_only_schema(schema: &TableSchema) -> bool {
    if !schema.foreign_keys.is_empty() || !schema.uniques.is_empty() {
        return false;
    }
    if schema.indexes.iter().any(|ix| ix.unique) {
        return false;
    }
    let mut pk = None;
    let mut count = 0usize;
    for (i, c) in schema.columns.iter().enumerate() {
        if c.primary_key {
            pk = Some(i);
            count += 1;
        }
    }
    if count != 1 {
        return false;
    }
    match schema.auto_increment_column() {
        Some(ai) => pk == Some(ai),
        None => false,
    }
}

thread_local! {
    pub(super) static META_TL: RefCell<(u64, HashMap<String, Arc<TableMeta>>)> =
        RefCell::new((0, HashMap::new()));
    pub(super) static AUTO_TL: RefCell<(u64, HashMap<String, Arc<AtomicI64>>)> =
        RefCell::new((0, HashMap::new()));
    pub(super) static AUTO_LAST_TL: RefCell<Option<(u64, String, Arc<AtomicI64>)>> =
        const { RefCell::new(None) };
}

pub(super) fn build_meta_map(state: &State) -> HashMap<String, Arc<TableMeta>> {
    let mut map = HashMap::new();
    for t in state.tables.values() {
        let name = t.schema.name.clone();
        let k = crate::fast_state::key_dir(&name);
        let has_triggers = state.has_triggers_for_table(&name);
        let has_fk = state.has_fk_involvement(&name);
        let needs_implicit = has_triggers || has_fk;
        map.insert(
            k,
            Arc::new(TableMeta {
                shardable: !needs_implicit && auto_pk_only_schema(&t.schema),
                schema: Arc::new(t.schema.clone()),
                row_count: AtomicU64::new(t.rows.len() as u64),
                needs_implicit,
            }),
        );
    }
    map
}

pub(super) fn refresh_meta(inner: &Inner, state: &State) {
    *inner.meta.write().unwrap_or_else(|e| e.into_inner()) = build_meta_map(state);
    inner
        .has_views
        .store(!state.views.is_empty(), std::sync::atomic::Ordering::Relaxed);
    inner
        .meta_version
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub(super) fn update_row_counts(inner: &Inner, state: &State, tables: &[String]) {
    if tables.is_empty() {
        return;
    }
    let map = inner.meta.read().unwrap_or_else(|e| e.into_inner());
    for t in tables {
        let kc = crate::fast_state::table_key(t);
        if let Some(meta) = map.get(kc.as_ref()) {
            meta.row_count
                .store(state.table_row_count(t), std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Apply one record by value (avoids cloning inserted rows on the commit hot path).
pub(super) fn apply_record_owned(state: &mut State, rec: WalRecord) -> SqlResult<u64> {
    match rec {
        WalRecord::CreateTable(schema) => state.create_table(schema).map(|_| 0),
        WalRecord::DropTable(name) => state.drop_table(&name).map(|_| 0),
        WalRecord::Truncate(name) => state.truncate(&name).map(|_| 0),
        WalRecord::Insert { table, rows } => {
            let n = rows.len() as u64;
            state
                .insert_with_ids_unchecked(&table, rows)
                .map(|_| n)
        }
        WalRecord::Update { table, changes } => state.update_unchecked(&table, &changes),
        WalRecord::Delete { table, ids } => state.delete(&table, &ids),
        WalRecord::AllocateIds { table, first, count } => {
            state.set_auto_after(&table, first, count).map(|_| 0)
        }
        WalRecord::Increment { table, key_cols, key_values, changes } => {
            state.increment_by_key(&table, &key_cols, &key_values, &changes)
        }
        WalRecord::Txn(ops) => {
            state.apply_txn_ops(&ops)?;
            Ok(0)
        }
        WalRecord::CreateView { name, columns, query_sql } => state
            .create_view(ViewDef { name, columns, query_sql })
            .map(|_| 0),
        WalRecord::ReplaceView { name, columns, query_sql } => state
            .replace_view(ViewDef { name, columns, query_sql })
            .map(|_| 0),
        WalRecord::DropView { name } => state.drop_view(&name).map(|_| 0),
        WalRecord::CreateTrigger { name, table, timing, event, body_sql } => state
            .create_trigger(TriggerDef { name, table, timing, event, body_sql })
            .map(|_| 0),
        WalRecord::DropTrigger { name } => state.drop_trigger(&name).map(|_| 0),
        WalRecord::CreateRoutine { name, kind, params_sql, returns_sql, body_sql } => state
            .create_routine(RoutineDef { name, kind, params_sql, returns_sql, body_sql })
            .map(|_| 0),
        WalRecord::DropRoutine { name, kind } => state.drop_routine(&name, &kind).map(|_| 0),
        WalRecord::AlterTable(schema) => state.alter_table_schema(schema).map(|_| 0),
        WalRecord::CreateDatabase { name, charset, collation } => state
            .create_database_charset(&name, false, &charset, &collation)
            .map(|_| 0),
        WalRecord::DropDatabase { name } => state.drop_database(&name, false).map(|_| 0),
        WalRecord::CreateUser(user) => state.create_user(user).map(|_| 0),
        WalRecord::DropUser { name } => state.drop_user(&name).map(|_| 0),
        WalRecord::ReplaceUser(user) => state.replace_user(user).map(|_| 0),
        WalRecord::SetGlobalIsolation { level } => {
            let lvl = IsolationLevel::from_u8(level)
                .ok_or_else(|| corruption("invalid isolation level"))?;
            state.set_global_isolation(lvl);
            Ok(0)
        }
    }
}

/// Apply one record and return the number of affected rows (used for
/// OK-packet affected_rows).
#[allow(dead_code)]
pub(super) fn apply_record(state: &mut State, rec: &WalRecord) -> SqlResult<u64> {
    match rec {
        WalRecord::CreateTable(schema) => state.create_table(schema.clone()).map(|_| 0),
        WalRecord::DropTable(name) => state.drop_table(name).map(|_| 0),
        WalRecord::Truncate(name) => state.truncate(name).map(|_| 0),
        WalRecord::Insert { table, rows } => {
            let n = rows.len() as u64;
            state
                .insert_with_ids_unchecked(table, rows.clone())
                .map(|_| n)
        }
        WalRecord::Update { table, changes } => state.update(table, changes),
        WalRecord::Delete { table, ids } => state.delete(table, ids),
        WalRecord::AllocateIds { table, first, count } => {
            state.set_auto_after(table, *first, *count).map(|_| 0)
        }
        WalRecord::Increment { table, key_cols, key_values, changes } => {
            state.increment_by_key(table, key_cols, key_values, changes)
        }
        WalRecord::Txn(ops) => {
            state.apply_txn_ops(ops)?;
            Ok(0)
        }
        WalRecord::CreateView {
            name,
            columns,
            query_sql,
        } => state
            .create_view(ViewDef {
                name: name.clone(),
                columns: columns.clone(),
                query_sql: query_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::ReplaceView {
            name,
            columns,
            query_sql,
        } => state
            .replace_view(ViewDef {
                name: name.clone(),
                columns: columns.clone(),
                query_sql: query_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::DropView { name } => state.drop_view(name).map(|_| 0),
        WalRecord::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => state
            .create_trigger(TriggerDef {
                name: name.clone(),
                table: table.clone(),
                timing: timing.clone(),
                event: event.clone(),
                body_sql: body_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::DropTrigger { name } => state.drop_trigger(name).map(|_| 0),
        WalRecord::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => state
            .create_routine(RoutineDef {
                name: name.clone(),
                kind: kind.clone(),
                params_sql: params_sql.clone(),
                returns_sql: returns_sql.clone(),
                body_sql: body_sql.clone(),
            })
            .map(|_| 0),
        WalRecord::DropRoutine { name, kind } => state.drop_routine(name, kind).map(|_| 0),
        WalRecord::AlterTable(schema) => state.alter_table_schema(schema.clone()).map(|_| 0),
        WalRecord::CreateDatabase { name, charset, collation } => state
            .create_database_charset(name, false, charset, collation)
            .map(|_| 0),
        WalRecord::DropDatabase { name } => state.drop_database(name, false).map(|_| 0),
        WalRecord::CreateUser(user) => state.create_user(user.clone()).map(|_| 0),
        WalRecord::DropUser { name } => state.drop_user(name).map(|_| 0),
        WalRecord::ReplaceUser(user) => state.replace_user(user.clone()).map(|_| 0),
        WalRecord::SetGlobalIsolation { level } => {
            let lvl = IsolationLevel::from_u8(*level)
                .ok_or_else(|| corruption("invalid isolation level"))?;
            state.set_global_isolation(lvl);
            Ok(0)
        }
    }
}

fn truncate_wal(wal: &Mutex<WalFile>) -> SqlResult<()> {
    let mut wal = wal.lock().unwrap_or_else(|e| e.into_inner());
    wal.file.set_len(0).map_err(io_err)?;
    wal.file.sync_data().map_err(io_err)?;
    wal.len = 0;
    wal.cap = 0;
    Ok(())
}

pub(super) fn do_checkpoint(inner: &Inner) -> SqlResult<()> {
    {
        let state = inner.state.read().unwrap_or_else(|e| e.into_inner());
        write_snapshot(&inner.dir, &state)?;
    }
    truncate_wal(&inner.wal)?;
    for shard in &inner.fast_shards {
        truncate_wal(&shard.wal)?;
    }
    inner
        .sharded_writes
        .store(false, std::sync::atomic::Ordering::Release);
    Ok(())
}

pub(super) fn collect_tables_rec(rec: &WalRecord, inserts: &mut Vec<String>, reset: &mut Vec<String>) {
    match rec {
        WalRecord::CreateTable(schema) => reset.push(schema.name.clone()),
        WalRecord::DropTable(n) | WalRecord::Truncate(n) => reset.push(n.clone()),
        WalRecord::Insert { table, .. } => inserts.push(table.clone()),
        WalRecord::AllocateIds { table, .. } => inserts.push(table.clone()),
        WalRecord::Increment { table, .. } => inserts.push(table.clone()),
        WalRecord::Txn(ops) => {
            for op in ops {
                collect_tables_rec(op, inserts, reset);
            }
        }
        _ => {}
    }
}

/// Keep the parallel auto-increment reservation table coherent with applied
/// WAL records without ever lowering a concurrent reservation.
pub(super) fn sync_auto_allocs(inner: &Inner, recs: &[WalRecord]) {
    let mut inserted = Vec::new();
    let mut reset = Vec::new();
    for r in recs {
        collect_tables_rec(r, &mut inserted, &mut reset);
    }
    if inserted.is_empty() && reset.is_empty() {
        return;
    }
    let mut desired: Vec<(String, i64)> = Vec::new();
    if !inserted.is_empty() {
        let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
        for t in &inserted {
            if let Some(v) = st.auto_counter(t) {
                desired.push((t.clone(), v));
            }
        }
    }
    let mut map = inner.auto_allocs.write().unwrap_or_else(|e| e.into_inner());
    for t in reset {
        map.remove(&t);
    }
    for (t, v) in desired {
        if let Some(cur) = map.get(&t) {
            cur.fetch_max(v, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

pub(super) fn reply_result(payload: JobPayload, n: u64) -> OkVal {
    match payload {
        JobPayload::Unit => OkVal::Count(n),
        JobPayload::Insert(o) => OkVal::Insert(o),
        JobPayload::Ids(ids) => OkVal::Ids(ids),
    }
}
