//! Crash-safe storage engine: append-only write-ahead log + snapshot.
//!
//! Layout of a data directory:
//!
//! * `snapshot.dat` — full state as of the last checkpoint (written atomically
//!   via `snapshot.tmp` + rename, then fsynced).
//! * `wal.log` — every mutation since that checkpoint, framed and checksummed.
//!
//! Guarantees:
//!
//! * A mutation is durable before it is acknowledged: the record is appended
//!   and `fsync`ed, then applied in memory. `kill -9` therefore never loses a
//!   committed row.
//! * A half-written tail record (torn write, crash mid-`write`) is detected by
//!   magic/length/CRC and truncated; the rest of the log still replays.
//! * Replay is idempotent: inserts carry explicit row ids and are written as
//!   absolute records, so applying the same log twice yields the same state.
//!
//! Concurrency: one `RwLock` around state + log. Reads never block each other;
//! writers serialise (single-writer semantics, matching the goal).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};

use yasql_storage_api::state::State;
use yasql_storage_api::{
    table_not_found, InsertOutcome, RoutineDef, RowId, Storage, StorageKind, StoredRow,
    TableSchema, TableCommit, TriggerDef, UserDef, ViewDef,
};
use yasql_storage_api::locks::{DbLockMode, LockManager};
use yasql_storage_api::record::{frame, parse_frames};
pub use yasql_storage_api::record::{crc32, WalRecord};
use yasql_core::types::{IsolationLevel, MysqlError, SqlResult, Value};

pub const WAL_NAME: &str = "wal.log";
pub const SNAPSHOT_NAME: &str = "snapshot.dat";
const SNAPSHOT_MAGIC: &[u8; 8] = b"YSNAP005";

fn io_err<E: std::fmt::Display>(e: E) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: {}", e))
}

fn corruption(msg: impl Into<String>) -> MysqlError {
    MysqlError::new(1105, "HY000", format!("wal: corrupt record: {}", msg.into()))
}

// Shared WAL record codec lives in yasql-storage-api::record.

// ---------------------------------------------------------------------------
// engine
// ---------------------------------------------------------------------------

/// Success payload returned for a commit job.
#[derive(Debug, Clone)]
enum OkVal {
    Unit,
    Count(u64),
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

type Reply = std::sync::mpsc::SyncSender<SqlResult<OkVal>>;

enum JobBody {
    /// Prepared mutation record (row ids / auto ids already allocated).
    Prepared(WalRecord),
    /// Optimistic UPDATE: conflict check happens in the elected batch leader
    /// against the live state plus any earlier job in the same batch.
    UpdateChecked {
        table: String,
        changes: Vec<(RowId, Vec<(usize, Value)>)>,
        snapshot_ts: u64,
    },
    /// Explicit transaction: planned, logged and applied under the batch
    /// leader so first-committer-wins conflict detection sees prior commits.
    Txn {
        commits: Vec<TableCommit>,
        snapshot_ts: u64,
    },
    Checkpoint,
}

enum JobPayload {
    Unit,
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

struct Job {
    body: JobBody,
    payload: JobPayload,
    reply: Reply,
}

struct CommitQueue {
    jobs: Vec<Job>,
    /// True while one connection thread is acting as group-commit leader.
    leader: bool,
    inflight: usize,
    closed: bool,
}

struct WalFile {
    file: File,
    len: u64,
    syncs: u64,
    records: u64,
}

struct Inner {
    state: RwLock<State>,
    wal: Mutex<WalFile>,
    scanned: AtomicU64,
    dir: PathBuf,
    locks: LockManager,
    /// Multi-writer group-commit coordinator: any writer thread can become the
    /// leader, collect peers' prepared records, append + fsync once and apply
    /// the ordered batch. There is no dedicated per-commit applier thread.
    queue: Mutex<CommitQueue>,
    cv: std::sync::Condvar,
    /// Global monotonic row-id allocator (row ids are internal identities; a
    /// process-wide counter avoids a global lock on the insert hot path).
    next_row: AtomicU64,
    /// Per-table auto-increment reservation table; synchronised to state after
    /// DDL/checkpoint/replay so deleted high ids are not reused.
    auto_allocs: Mutex<HashMap<String, i64>>,
    /// Number of group-commit batches (prepared jobs batched together).
    wal_batches: AtomicU64,
}

pub struct WalStorage {
    inner: Arc<Inner>,
}

fn closed() -> MysqlError {
    MysqlError::new(1105, "HY000", "storage is shutting down")
}

fn append_batch(wal: &Mutex<WalFile>, recs: &[WalRecord]) -> SqlResult<()> {
    let mut buf = Vec::new();
    for rec in recs {
        buf.extend_from_slice(&frame(&rec.encode()));
    }
    let mut guard = wal.lock().unwrap_or_else(|e| e.into_inner());
    guard.file.write_all(&buf).map_err(io_err)?;
    guard.file.sync_data().map_err(io_err)?;
    guard.len += buf.len() as u64;
    guard.syncs += 1;
    guard.records += recs.len() as u64;
    Ok(())
}

/// Apply one record and return the number of affected rows (used for
/// OK-packet affected_rows).
fn apply_record(state: &mut State, rec: &WalRecord) -> SqlResult<u64> {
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
        WalRecord::CreateDatabase { name } => state.create_database(name, false).map(|_| 0),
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

fn do_checkpoint(inner: &Inner) -> SqlResult<()> {
    {
        let state = inner.state.read().unwrap_or_else(|e| e.into_inner());
        write_snapshot(&inner.dir, &state)?;
    }
    let mut wal = inner.wal.lock().unwrap_or_else(|e| e.into_inner());
    wal.file.set_len(0).map_err(io_err)?;
    wal.file.sync_data().map_err(io_err)?;
    wal.len = 0;
    Ok(())
}

fn collect_tables_rec(rec: &WalRecord, inserts: &mut Vec<String>, reset: &mut Vec<String>) {
    match rec {
        WalRecord::CreateTable(schema) => reset.push(schema.name.clone()),
        WalRecord::DropTable(n) | WalRecord::Truncate(n) => reset.push(n.clone()),
        WalRecord::Insert { table, .. } => inserts.push(table.clone()),
        WalRecord::AllocateIds { table, .. } => inserts.push(table.clone()),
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
fn sync_auto_allocs(inner: &Inner, recs: &[WalRecord]) {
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
    let mut map = inner.auto_allocs.lock().unwrap_or_else(|e| e.into_inner());
    for t in reset {
        map.remove(&t);
    }
    for (t, v) in desired {
        if let Some(slot) = map.get_mut(&t) {
            if v > *slot {
                *slot = v;
            }
        }
    }
}

fn finish_jobs(inner: &Inner, n: usize) {
    let mut q = inner.queue.lock().unwrap_or_else(|e| e.into_inner());
    q.inflight = q.inflight.saturating_sub(n);
    inner.cv.notify_all();
}

fn reply_result(payload: JobPayload, n: u64) -> OkVal {
    match payload {
        JobPayload::Unit => OkVal::Count(n),
        JobPayload::Insert(o) => OkVal::Insert(o),
        JobPayload::Ids(ids) => OkVal::Ids(ids),
    }
}

/// Process a batch of prepared single-statement / optimistic-update jobs with
/// one WAL append+fsync when the whole batch validates.
fn process_prepared_batch(inner: &Arc<Inner>, jobs: Vec<Job>) {
    let mut planned: Vec<(WalRecord, JobPayload, Reply)> = Vec::new();
    let mut errors: Vec<(Reply, SqlResult<OkVal>)> = Vec::new();
    {
        let state = inner.state.read().unwrap_or_else(|e| e.into_inner());
        let mut batch_changed: std::collections::HashSet<(String, RowId)> =
            std::collections::HashSet::new();
        for job in jobs {
            match job.body {
                JobBody::Prepared(rec) => {
                    match &rec {
                        WalRecord::Update { table, changes } => {
                            for (id, _) in changes {
                                batch_changed.insert((table.clone(), *id));
                            }
                        }
                        WalRecord::Delete { table, ids } => {
                            for id in ids {
                                batch_changed.insert((table.clone(), *id));
                            }
                        }
                        _ => {}
                    }
                    planned.push((rec, job.payload, job.reply));
                }
                JobBody::UpdateChecked {
                    table,
                    changes,
                    snapshot_ts,
                } => {
                    let conflict = changes.iter().any(|(id, _)| {
                        state.row_changed_since(&table, *id, snapshot_ts)
                            || batch_changed.contains(&(table.clone(), *id))
                    });
                    if conflict {
                        errors.push((job.reply, Err(yasql_storage_api::state::conflict_error())));
                    } else {
                        for (id, _) in &changes {
                            batch_changed.insert((table.clone(), *id));
                        }
                        planned.push((
                            WalRecord::Update { table, changes },
                            job.payload,
                            job.reply,
                        ));
                    }
                }
                JobBody::Txn { .. } | JobBody::Checkpoint => {
                    let _ = job.reply.send(Err(MysqlError::new(
                        1105,
                        "HY000",
                        "internal commit job ordering error",
                    )));
                }
            }
        }
    }

    if planned.is_empty() {
        for (reply, r) in errors {
            let _ = reply.send(r);
        }
        return;
    }
    let recs: Vec<WalRecord> = planned.iter().map(|(r, _, _)| r.clone()).collect();
    let valid = {
        let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
        st.validate_batch(&recs).is_ok()
    };
    if valid {
        inner.wal_batches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Err(e) = append_batch(&inner.wal, &recs) {
            for (_, _, reply) in planned {
                let _ = reply.send(Err(e.clone()));
            }
            for (reply, r) in errors {
                let _ = reply.send(r);
            }
            return;
        }
        let applied: Vec<u64> = {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            recs.iter().map(|r| apply_record(&mut st, r).unwrap_or(0)).collect()
        };
        sync_auto_allocs(inner, &recs);
        for (i, (_, payload, reply)) in planned.into_iter().enumerate() {
            let out = reply_result(payload, applied.get(i).copied().unwrap_or(0));
            let _ = reply.send(Ok(out));
        }
        for (reply, r) in errors {
            let _ = reply.send(r);
        }
        return;
    }

    // Fallback: validate/append/apply one by one so one bad statement does not
    // fail its neighbours.
    for (reply, r) in errors {
        let _ = reply.send(r);
    }
    for (rec, payload, reply) in planned {
        let ok = {
            let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
            st.validate_batch(std::slice::from_ref(&rec))
        };
        if let Err(e) = ok {
            let _ = reply.send(Err(e));
            continue;
        }
        if let Err(e) = append_batch(&inner.wal, std::slice::from_ref(&rec)) {
            let _ = reply.send(Err(e));
            continue;
        }
        let n = {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            match apply_record(&mut st, &rec) {
                Ok(n) => n,
                Err(e) => {
                    let _ = reply.send(Err(e));
                    continue;
                }
            }
        };
        sync_auto_allocs(inner, std::slice::from_ref(&rec));
        let _ = reply.send(Ok(reply_result(payload, n)));
    }
}

fn process_txn_job(inner: &Arc<Inner>, commits: Vec<TableCommit>, snapshot_ts: u64, reply: Reply) {
    let planned = {
        let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
        st.plan_txn(&commits, snapshot_ts)
    };
    let ops = match planned {
        Err(e) => {
            let _ = reply.send(Err(e));
            return;
        }
        Ok(ops) => ops,
    };
    let rec = WalRecord::Txn(ops.clone());
    if let Err(e) = append_batch(&inner.wal, std::slice::from_ref(&rec)) {
        let _ = reply.send(Err(e));
        return;
    }
    let res = {
        let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
        st.apply_txn_ops(&ops)
    };
    if res.is_ok() {
        sync_auto_allocs(inner, std::slice::from_ref(&rec));
    }
    let _ = reply.send(res.map(|_| OkVal::Unit));
}

fn process_jobs(inner: &Arc<Inner>, jobs: Vec<Job>) {
    let total = jobs.len();
    let mut prepared = Vec::new();
    for job in jobs {
        match job.body {
            JobBody::Prepared(_) | JobBody::UpdateChecked { .. } => prepared.push(job),
            JobBody::Txn {
                commits,
                snapshot_ts,
            } => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, std::mem::take(&mut prepared));
                }
                process_txn_job(inner, commits, snapshot_ts, job.reply);
            }
            JobBody::Checkpoint => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, std::mem::take(&mut prepared));
                }
                let res = do_checkpoint(inner);
                let _ = job.reply.send(res.map(|_| OkVal::Unit));
            }
        }
    }
    if !prepared.is_empty() {
        process_prepared_batch(inner, prepared);
    }
    finish_jobs(inner, total);
}

/// Any writer thread may become the group-commit leader. The leader waits a
/// short coalescing window, drains all queued prepared jobs, appends them in
/// one write + fsync, applies the ordered batch and replies; there is no
/// persistent single applier thread.
fn run_leader(inner: &Arc<Inner>) {
    loop {
        let jobs = {
            let mut q = inner.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.jobs.is_empty() {
                q.leader = false;
                inner.cv.notify_all();
                return;
            }
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_micros(250);
            while q.jobs.len() < 256 {
                let now = std::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let (guard, _) = inner
                    .cv
                    .wait_timeout(q, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                q = guard;
            }
            std::mem::take(&mut q.jobs)
        };
        process_jobs(inner, jobs);
    }
}

fn submit_job(inner: &Arc<Inner>, body: JobBody, payload: JobPayload) -> SqlResult<OkVal> {
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    let lead = {
        let mut q = inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return Err(closed());
        }
        q.jobs.push(Job { body, payload, reply });
        q.inflight += 1;
        let lead = !q.leader;
        if lead {
            q.leader = true;
        }
        inner.cv.notify_all();
        lead
    };
    if lead {
        run_leader(inner);
    }
    rx.recv().map_err(|_| closed())?
}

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

    fn submit_op(&self, rec: WalRecord) -> SqlResult<u64> {
        match submit_job(&self.inner, JobBody::Prepared(rec), JobPayload::Unit)? {
            OkVal::Count(n) => Ok(n),
            _ => Ok(0),
        }
    }

    fn reserve_row_ids(&self, table: &str, count: usize) -> SqlResult<Vec<RowId>> {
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

    fn initial_auto(&self, table: &str) -> SqlResult<i64> {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .auto_counter(table)
            .ok_or_else(|| err_table_missing(table))
    }

    fn prepare_insert(&self, table: &str, rows: Vec<Vec<Value>>) -> SqlResult<(WalRecord, InsertOutcome)> {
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

fn replay_or_fail(state: &mut State, rec: &WalRecord) -> io::Result<()> {
    apply_replay(state, rec).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn apply_replay(state: &mut State, rec: &WalRecord) -> SqlResult<()> {
    let outcome = match rec {
        WalRecord::CreateTable(schema) => {
            if !state.has_table(&schema.name) {
                state.create_table(schema.clone())
            } else {
                Ok(())
            }
        }
        WalRecord::DropTable(name) => state.drop_table(name),
        WalRecord::Truncate(name) => state.truncate(name),
        WalRecord::Insert { table, rows } => {
            state.insert_with_ids_unchecked(table, rows.clone()).map(|_| ())
        }
        WalRecord::Update { table, changes } => state.update(table, changes).map(|_| ()),
        WalRecord::Delete { table, ids } => state.delete(table, ids).map(|_| ()),
        WalRecord::AllocateIds { table, first, count } => state.set_auto_after(table, *first, *count),
        WalRecord::Txn(ops) => state.apply_txn_ops(ops),
        WalRecord::CreateView {
            name,
            columns,
            query_sql,
        } => {
            let def = ViewDef {
                name: name.clone(),
                columns: columns.clone(),
                query_sql: query_sql.clone(),
            };
            match state.create_view(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1050 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::ReplaceView {
            name,
            columns,
            query_sql,
        } => state.replace_view(ViewDef {
            name: name.clone(),
            columns: columns.clone(),
            query_sql: query_sql.clone(),
        }),
        WalRecord::DropView { name } => {
            let _ = state.drop_view(name);
            Ok(())
        }
        WalRecord::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => {
            let def = TriggerDef {
                name: name.clone(),
                table: table.clone(),
                timing: timing.clone(),
                event: event.clone(),
                body_sql: body_sql.clone(),
            };
            match state.create_trigger(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1359 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::DropTrigger { name } => {
            let _ = state.drop_trigger(name);
            Ok(())
        }
        WalRecord::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => {
            let def = RoutineDef {
                name: name.clone(),
                kind: kind.clone(),
                params_sql: params_sql.clone(),
                returns_sql: returns_sql.clone(),
                body_sql: body_sql.clone(),
            };
            match state.create_routine(def) {
                Ok(()) => Ok(()),
                Err(e) if e.code == 1304 => Ok(()),
                Err(e) => Err(e),
            }
        }
        WalRecord::DropRoutine { name, kind } => {
            let _ = state.drop_routine(name, kind);
            Ok(())
        }
        WalRecord::AlterTable(schema) => state.alter_table_schema(schema.clone()),
        WalRecord::CreateDatabase { name } => {
            let _ = state.create_database(name, true);
            Ok(())
        }
        WalRecord::DropDatabase { name } => {
            let _ = state.drop_database(name, false);
            Ok(())
        }
        WalRecord::CreateUser(user) => {
            let _ = state.create_user(user.clone());
            Ok(())
        }
        WalRecord::DropUser { name } => {
            let _ = state.drop_user(name);
            Ok(())
        }
        WalRecord::ReplaceUser(user) => state.replace_user(user.clone()),
        WalRecord::SetGlobalIsolation { level } => {
            if let Some(lvl) = IsolationLevel::from_u8(*level) {
                state.set_global_isolation(lvl);
            }
            Ok(())
        }
    };
    match outcome {
        // a log written for a table that is already gone is not fatal
        Err(e) if e.code == 1146 || e.code == 1051 => Ok(()),
        other => other,
    }
}

fn write_snapshot(dir: &Path, state: &State) -> SqlResult<()> {
    let mut buf = Vec::new();
    buf.extend_from_slice(SNAPSHOT_MAGIC);
    buf.extend_from_slice(&state.current_ts().to_le_bytes());
    for schema in state.list_tables() {
        buf.extend_from_slice(&frame(&WalRecord::CreateTable(schema.clone()).encode()));
        let rows = state.scan(&schema.name)?;
        if !rows.is_empty() {
            buf.extend_from_slice(
                &frame(
                    &WalRecord::Insert {
                        table: schema.name.clone(),
                        rows: rows.into_iter().map(|r| (r.id, r.values)).collect(),
                    }
                    .encode(),
                ),
            );
        }
        if let Some(next_auto) = state.auto_counter(&schema.name) {
            buf.extend_from_slice(
                &frame(
                    &WalRecord::AllocateIds {
                        table: schema.name.clone(),
                        first: next_auto,
                        count: 0,
                    }
                    .encode(),
                ),
            );
        }
    }

    for v in state.list_views() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateView {
                name: v.name,
                columns: v.columns,
                query_sql: v.query_sql,
            }
            .encode(),
        ));
    }
    for t in state.list_triggers() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateTrigger {
                name: t.name,
                table: t.table,
                timing: t.timing,
                event: t.event,
                body_sql: t.body_sql,
            }
            .encode(),
        ));
    }
    for r in state.list_routines() {
        buf.extend_from_slice(&frame(
            &WalRecord::CreateRoutine {
                name: r.name,
                kind: r.kind,
                params_sql: r.params_sql,
                returns_sql: r.returns_sql,
                body_sql: r.body_sql,
            }
            .encode(),
        ));
    }

    if state.global_isolation() != IsolationLevel::RepeatableRead {
        buf.extend_from_slice(
            &frame(
                &WalRecord::SetGlobalIsolation {
                    level: state.global_isolation().as_u8(),
                }
                .encode(),
            ),
        );
    }
    for db in state.list_databases() {
        buf.extend_from_slice(&frame(&WalRecord::CreateDatabase { name: db }.encode()));
    }
    for user in state.list_users() {
        buf.extend_from_slice(&frame(&WalRecord::CreateUser(user).encode()));
    }

    let tmp = dir.join("snapshot.tmp");
    let final_path = dir.join(SNAPSHOT_NAME);
    {
        let mut f = File::create(&tmp).map_err(io_err)?;
        f.write_all(&buf).map_err(io_err)?;
        f.sync_all().map_err(io_err)?;
    }
    fs::rename(&tmp, &final_path).map_err(io_err)?;
    Ok(())
}

fn err_table_missing(table: &str) -> MysqlError {
    table_not_found("yasql", table)
}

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
        })
        .map(|_| ())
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use yasql_storage_api::record::KIND_DROP;
    use yasql_core::types::{Column, DataType};

    use super::*;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "yasql-wal-{}-{}-{}",
                std::process::id(),
                n,
                tag
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn open(dir: &TempDir) -> WalStorage {
        WalStorage::open(&dir.path).expect("open wal storage")
    }

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        assert_ne!(crc32(b"a"), crc32(b"b"));
    }

    #[test]
    fn record_codec_roundtrip() {
        let mut id = Column::new("id", DataType::Int);
        id.auto_increment = true;
        id.primary_key = true;
        id.nullable = false;
        let schema = TableSchema::new(
            "t",
            vec![
                id,
                Column::new("name", DataType::VarChar(32)),
                Column::new("score", DataType::Double),
                Column::new("note", DataType::Text),
            ],
        );
        let mut big = Column::new("b", DataType::BigInt);
        big.default = Some(Value::Int(-7));
        let mut schema2 = schema.clone();
        schema2.columns.push(big);

        let records = vec![
            WalRecord::CreateTable(schema),
            WalRecord::CreateTable(schema2),
            WalRecord::DropTable("t".into()),
            WalRecord::Truncate("t".into()),
            WalRecord::Insert {
                table: "t".into(),
                rows: vec![
                    (1, vec![Value::Int(5), Value::Null, Value::Double(1.25), Value::Str("x".into())]),
                    (2, vec![Value::Int(-5), Value::Str("a'b".into()), Value::Null, Value::Str("".into())]),
                ],
            },
            WalRecord::Update {
                table: "t".into(),
                changes: vec![(1, vec![(1, Value::Str("new".into())), (2, Value::Double(9.5))])],
            },
            WalRecord::Delete {
                table: "t".into(),
                ids: vec![1, 2, 3],
            },
            WalRecord::AllocateIds {
                table: "t".into(),
                first: 42,
                count: 7,
            },
        ];

        for rec in records {
            let encoded = rec.encode();
            let decoded = WalRecord::decode(&encoded).expect("decode");
            assert_eq!(decoded, rec, "roundtrip for {:?}", rec);
        }
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(WalRecord::decode(&[]).is_err());
        assert!(WalRecord::decode(&[99]).is_err());
        assert!(WalRecord::decode(&[KIND_DROP, 0, 0]).is_err());
        // trailing bytes are rejected so frame boundaries stay trustworthy
        let mut ok = WalRecord::DropTable("t".into()).encode();
        ok.push(0);
        assert!(WalRecord::decode(&ok).is_err());
    }

    #[test]
    fn frames_detect_torn_tail() {
        let good = frame(&WalRecord::DropTable("t".into()).encode());
        let (_, len) = parse_frames(&good);
        assert_eq!(len, good.len());

        // truncate in the middle of the payload
        let (records, len2) = parse_frames(&good[..good.len() - 2]);
        assert!(records.is_empty());
        assert_eq!(len2, 0);

        // flip a byte: CRC must reject it
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        let (records, len3) = parse_frames(&bad);
        assert!(records.is_empty());
        assert_eq!(len3, 0);
    }

    #[test]
    fn conformance() {
        let dir = TempDir::new("conformance");
        let storage = open(&dir);
        yasql_storage_api::conformance::run_conformance(&storage);
    }

    #[test]
    fn data_survives_unclean_shutdown() {
        let dir = TempDir::new("crash");
        {
            let storage = open(&dir);
            yasql_storage_api::conformance::seed_simple_table(&storage);
            storage
                .insert(
                    "t",
                    vec![
                        vec![Value::Int(1), Value::Str("alice".into()), Value::Double(9.5)],
                        vec![Value::Int(2), Value::Str("bob".into()), Value::Null],
                    ],
                )
                .unwrap();
            // simulate `kill -9`: skip Drop/checkpoint entirely
            std::mem::forget(storage);
        }

        let reopened = open(&dir);
        let rows = reopened.scan("t").expect("table survived");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].values[1], Value::Str("alice".into()));
        assert_eq!(rows[1].values[2], Value::Null);
        assert_eq!(reopened.list_tables().len(), 1);
        assert!(dir.path.join(WAL_NAME).exists());
    }

    #[test]
    fn torn_tail_is_truncated_and_recovered() {
        let dir = TempDir::new("torn");
        {
            let storage = open(&dir);
            yasql_storage_api::conformance::seed_simple_table(&storage);
            storage
                .insert("t", vec![vec![Value::Int(7), Value::Str("seven".into()), Value::Null]])
                .unwrap();
            std::mem::forget(storage);
        }

        let wal_path = dir.path.join(WAL_NAME);
        let before = fs::metadata(&wal_path).unwrap().len();
        // append a half-written record, as a crash mid-write would leave
        {
            let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
            let mut partial = frame(&WalRecord::DropTable("t".into()).encode());
            partial.truncate(partial.len() - 3);
            f.write_all(&partial).unwrap();
            f.sync_all().unwrap();
        }
        assert!(fs::metadata(&wal_path).unwrap().len() > before);

        let reopened = open(&dir);
        assert_eq!(reopened.scan("t").unwrap().len(), 1, "row survived the torn tail");
        assert!(
            fs::metadata(&wal_path).unwrap().len() <= before,
            "torn tail must be truncated"
        );
        // and the table was not dropped by the partial record
        assert!(reopened.schema("t").is_some());
    }

    #[test]
    fn garbage_tail_does_not_break_startup() {
        let dir = TempDir::new("garbage");
        {
            let storage = open(&dir);
            yasql_storage_api::conformance::seed_simple_table(&storage);
            storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
            std::mem::forget(storage);
        }
        {
            let mut f = OpenOptions::new().append(true).open(dir.path.join(WAL_NAME)).unwrap();
            f.write_all(&[0xff; 64]).unwrap();
            f.sync_all().unwrap();
        }
        let reopened = open(&dir);
        assert_eq!(reopened.scan("t").unwrap().len(), 1);
    }

    #[test]
    fn checkpoint_compacts_the_log() {
        let dir = TempDir::new("checkpoint");
        let storage = open(&dir);
        yasql_storage_api::conformance::seed_simple_table(&storage);
        storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
        assert!(storage.wal_len() > 0);
        storage.checkpoint().unwrap();
        assert_eq!(storage.wal_len(), 0);
        assert!(dir.path.join(SNAPSHOT_NAME).exists());
        drop(storage);

        let reopened = open(&dir);
        assert_eq!(reopened.scan("t").unwrap().len(), 1);
        assert_eq!(reopened.wal_len(), 0, "checkpoint on drop leaves an empty log");
    }

    #[test]
    fn auto_increment_survives_restart() {
        let dir = TempDir::new("autoinc");
        {
            let storage = open(&dir);
            storage
                .create_table(yasql_storage_api::conformance::simple_schema("t"))
                .unwrap();
            let ids = storage.allocate_auto_ids("t", 3).unwrap();
            assert_eq!(ids, vec![1, 2, 3]);
            std::mem::forget(storage);
        }
        let reopened = open(&dir);
        assert_eq!(reopened.allocate_auto_ids("t", 1).unwrap(), vec![4]);
    }

    #[test]
    fn replay_is_idempotent() {
        let dir = TempDir::new("idem");
        {
            let storage = open(&dir);
            yasql_storage_api::conformance::seed_simple_table(&storage);
            storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
            storage.update("t", &[(1, vec![(1, Value::Str("x".into()))])]).unwrap();
            storage.delete("t", &[1]).unwrap();
            std::mem::forget(storage);
        }
        // replaying the same log onto the same base state must be stable
        let snapshot = |dir: &TempDir| -> Vec<(RowId, Vec<Value>)> {
            let s = open(dir);
            let rows = s.scan("t").unwrap();
            std::mem::forget(s);
            rows.into_iter().map(|r| (r.id, r.values)).collect()
        };
        assert_eq!(snapshot(&dir), snapshot(&dir));
    }

    #[test]
    fn auto_counter_replay_is_deterministic() {
        // the same log replayed into two independent directories must yield the
        // same next auto-increment value
        let a = TempDir::new("det-a");
        let b = TempDir::new("det-b");
        {
            let s = open(&a);
            s.create_table(yasql_storage_api::conformance::simple_schema("t")).unwrap();
            s.insert(
                "t",
                vec![
                    vec![Value::Null, Value::Str("a".into()), Value::Null],
                    vec![Value::Null, Value::Str("b".into()), Value::Null],
                ],
            )
            .unwrap();
            std::mem::forget(s);
        }
        fs::copy(a.path.join(WAL_NAME), b.path.join(WAL_NAME)).unwrap();

        let sa = open(&a);
        let sb = open(&b);
        assert_eq!(
            sa.allocate_auto_ids("t", 1).unwrap(),
            sb.allocate_auto_ids("t", 1).unwrap(),
            "auto-increment replay must be deterministic"
        );
    }

    #[test]
    fn unique_constraints_survive_restart() {
        let dir = TempDir::new("unique");
        {
            let s = open(&dir);
            let mut id = Column::new("id", DataType::Int);
            id.primary_key = true;
            id.nullable = false;
            let mut email = Column::new("email", DataType::VarChar(32));
            email.unique = true;
            s.create_table(
                TableSchema::new("u", vec![id, email]).with_uniques(vec![vec![1]]),
            )
            .unwrap();
            s.insert("u", vec![vec![Value::Int(1), Value::Str("a".into())]])
                .unwrap();
            std::mem::forget(s);
        }
        let s = open(&dir);
        let schema = s.schema("u").expect("schema survived");
        assert_eq!(schema.uniques, vec![vec![1]]);
        assert!(schema.columns[0].primary_key);
        assert!(schema.columns[1].unique);
        // enforcement works after recovery, including the primary key
        assert_eq!(
            s.insert("u", vec![vec![Value::Int(2), Value::Str("a".into())]])
                .unwrap_err()
                .code,
            1062
        );
        assert_eq!(
            s.insert("u", vec![vec![Value::Int(1), Value::Str("b".into())]])
                .unwrap_err()
                .code,
            1062
        );
    }

    #[test]
    fn stats_report_log_size() {
        let dir = TempDir::new("stats");
        let storage = open(&dir);
        yasql_storage_api::conformance::seed_simple_table(&storage);
        storage.insert("t", vec![vec![Value::Int(1), Value::Null, Value::Null]]).unwrap();
        let stats = storage.stats();
        let wal_bytes = stats.iter().find(|(k, _)| k == "wal_bytes").unwrap().1;
        assert!(wal_bytes > 0);
        assert!(stats.iter().any(|(k, v)| k == "wal_syncs" && *v > 0));
    }

    #[test]
    fn concurrent_readers_see_committed_rows() {
        use std::sync::Arc;
        use std::thread;

        let dir = TempDir::new("concurrent");
        let storage = Arc::new(open(&dir));
        yasql_storage_api::conformance::seed_simple_table(storage.as_ref());

        let mut handles = Vec::new();
        for w in 0..3 {
            let s = storage.clone();
            handles.push(thread::spawn(move || {
                for i in 0..20 {
                    s.insert(
                        "t",
                        vec![vec![Value::Int(w * 100 + i), Value::Str("x".into()), Value::Null]],
                    )
                    .unwrap();
                }
            }));
        }
        for r in 0..3 {
            let s = storage.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..20 {
                    let rows = s.scan("t").unwrap();
                    assert!(rows.len() <= 60, "reader {} saw too many rows", r);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(storage.row_count("t"), 60);
        storage.checkpoint().unwrap();
        assert_eq!(storage.row_count("t"), 60);
    }
}
