use super::*;
use super::replay::write_snapshot;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};
use yasql_storage_api::state::State;
use yasql_storage_api::{
    InsertOutcome, RoutineDef, RowId, TableCommit, TriggerDef, ViewDef,
};
use yasql_storage_api::locks::LockManager;
use yasql_storage_api::record::{frame, WalRecord};
use yasql_core::types::{IsolationLevel, MysqlError, SqlResult, Value};

/// Success payload returned for a commit job.
#[derive(Debug, Clone)]
pub(super) enum OkVal {
    Unit,
    Count(u64),
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

pub(super) type Reply = std::sync::mpsc::SyncSender<SqlResult<OkVal>>;

pub(super) enum JobBody {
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

pub(super) enum JobPayload {
    Unit,
    Insert(InsertOutcome),
    Ids(Vec<i64>),
}

pub(super) struct Job {
    pub(super) body: JobBody,
    pub(super) payload: JobPayload,
    pub(super) reply: Reply,
}

pub(super) struct CommitQueue {
    pub(super) jobs: Vec<Job>,
    /// True while one connection thread is acting as group-commit leader.
    pub(super) leader: bool,
    pub(super) inflight: usize,
    pub(super) closed: bool,
}

pub(super) struct WalFile {
    pub(super) file: File,
    pub(super) len: u64,
    pub(super) syncs: u64,
    pub(super) records: u64,
}

pub(super) struct Inner {
    pub(super) state: RwLock<State>,
    pub(super) wal: Mutex<WalFile>,
    pub(super) scanned: AtomicU64,
    pub(super) dir: PathBuf,
    pub(super) locks: LockManager,
    /// Multi-writer group-commit coordinator: any writer thread can become the
    /// leader, collect peers' prepared records, append + fsync once and apply
    /// the ordered batch. There is no dedicated per-commit applier thread.
    pub(super) queue: Mutex<CommitQueue>,
    pub(super) cv: std::sync::Condvar,
    /// Global monotonic row-id allocator (row ids are internal identities; a
    /// process-wide counter avoids a global lock on the insert hot path).
    pub(super) next_row: AtomicU64,
    /// Per-table auto-increment reservation table; synchronised to state after
    /// DDL/checkpoint/replay so deleted high ids are not reused.
    pub(super) auto_allocs: Mutex<HashMap<String, i64>>,
    /// Number of group-commit batches (prepared jobs batched together).
    pub(super) wal_batches: AtomicU64,
}

pub struct WalStorage {
    pub(super) inner: Arc<Inner>,
}

pub(super) fn closed() -> MysqlError {
    MysqlError::new(1105, "HY000", "storage is shutting down")
}

pub(super) fn append_batch(wal: &Mutex<WalFile>, recs: &[WalRecord]) -> SqlResult<()> {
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

pub(super) fn do_checkpoint(inner: &Inner) -> SqlResult<()> {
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

pub(super) fn collect_tables_rec(rec: &WalRecord, inserts: &mut Vec<String>, reset: &mut Vec<String>) {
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

pub(super) fn finish_jobs(inner: &Inner, n: usize) {
    let mut q = inner.queue.lock().unwrap_or_else(|e| e.into_inner());
    q.inflight = q.inflight.saturating_sub(n);
    inner.cv.notify_all();
}

pub(super) fn reply_result(payload: JobPayload, n: u64) -> OkVal {
    match payload {
        JobPayload::Unit => OkVal::Count(n),
        JobPayload::Insert(o) => OkVal::Insert(o),
        JobPayload::Ids(ids) => OkVal::Ids(ids),
    }
}

/// Process a batch of prepared single-statement / optimistic-update jobs with
/// one WAL append+fsync when the whole batch validates.
pub(super) fn process_prepared_batch(inner: &Arc<Inner>, jobs: Vec<Job>) {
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

pub(super) fn process_txn_job(inner: &Arc<Inner>, commits: Vec<TableCommit>, snapshot_ts: u64, reply: Reply) {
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

pub(super) fn process_jobs(inner: &Arc<Inner>, jobs: Vec<Job>) {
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
pub(super) fn run_leader(inner: &Arc<Inner>) {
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

pub(super) fn submit_job(inner: &Arc<Inner>, body: JobBody, payload: JobPayload) -> SqlResult<OkVal> {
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
