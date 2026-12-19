use super::*;
use std::rc::Rc;
use super::record::*;
use super::engine_core::*;

fn ack_inline_enabled() -> bool {
    static INLINE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INLINE.get_or_init(|| {
        std::env::var("YASQL_ACK_INLINE")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

fn ack_inline_split() -> usize {
    static SPLIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SPLIT.get_or_init(|| {
        std::env::var("YASQL_ACK_SPLIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(usize::MAX)
    })
}

fn deliver_acks(inner: &Arc<Inner>, callbacks: Vec<(AckFn, SqlResult<OkVal>)>) {
    if callbacks.is_empty() {
        return;
    }
    if !ack_inline_enabled() {
        inner.ack_queue.push_callbacks(callbacks);
        return;
    }
    let split = ack_inline_split();
    if split >= callbacks.len() {
        for (cb, res) in callbacks {
            cb(res);
        }
        return;
    }
    let mut iter = callbacks.into_iter();
    let inline_part: Vec<(AckFn, SqlResult<OkVal>)> = iter.by_ref().take(split).collect();
    let rest: Vec<(AckFn, SqlResult<OkVal>)> = iter.collect();
    if !rest.is_empty() {
        inner.ack_queue.push_callbacks(rest);
    }
    for (cb, res) in inline_part {
        cb(res);
    }
}

/// Process a batch of prepared single-statement / optimistic-update jobs with
/// one WAL append+fsync when the whole batch validates.
pub(super) fn process_prepared_batch(inner: &Arc<Inner>, wal: &Mutex<WalFile>, jobs: Vec<Job>, outbox: &mut Outbox) {
    let job_count = jobs.len();
    let mut planned: Vec<(WalRecord, JobPayload, Reply)> = Vec::with_capacity(job_count);
    let mut errors: Vec<(Reply, SqlResult<OkVal>)> = Vec::new();
    let mut all_auto_insert = true;
    let valid = {
        let state = inner.state.read().unwrap_or_else(|e| e.into_inner());
        let mut batch_changed: std::collections::HashSet<(String, RowId)> =
            std::collections::HashSet::new();
        for job in jobs {
            match job.body {
                JobBody::PreparedAutoInsert(rec) => {
                    all_auto_insert &= matches!(rec, WalRecord::Insert { .. });
                    planned.push((rec, job.payload, job.id));
                }
                JobBody::Prepared(rec) => {
                    all_auto_insert = false;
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
                    planned.push((rec, job.payload, job.id));
                }
                JobBody::UpdateChecked {
                    table,
                    changes,
                    snapshot_ts,
                } => {
                    all_auto_insert = false;
                    let conflict = changes.iter().any(|(id, _)| {
                        state.row_changed_since(&table, *id, snapshot_ts)
                            || batch_changed.contains(&(table.clone(), *id))
                    });
                    if conflict {
                        errors.push((job.id, Err(crate::fast_state::conflict_error())));
                    } else {
                        for (id, _) in &changes {
                            batch_changed.insert((table.clone(), *id));
                        }
                        planned.push((
                            WalRecord::Update { table, changes },
                            job.payload,
                            job.id,
                        ));
                    }
                }
                JobBody::Increment { table, key_cols, key_values, changes } => {
                    all_auto_insert = false;
                    planned.push((
                        WalRecord::Increment { table, key_cols, key_values, changes },
                        job.payload,
                        job.id,
                    ));
                }
                JobBody::Txn { .. } | JobBody::Checkpoint => {
                    outbox.push((
                        job.id,
                        Err(MysqlError::new(
                            1105,
                            "HY000",
                            "internal commit job ordering error",
                        )),
                    ));
                }
            }
        }
        if planned.is_empty() {
            false
        } else if all_auto_insert {
            true
        } else {
            let recs: Vec<&WalRecord> = planned.iter().map(|(r, _, _)| r).collect();
            state.validate_batch_refs(&recs).is_ok()
        }
    };
    if planned.is_empty() {
        outbox.extend(errors);
        return;
    }
    let recs: Vec<&WalRecord> = planned.iter().map(|(r, _, _)| r).collect();
    if valid {
        inner.wal_batches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Err(e) = append_batch_refs(wal, &recs) {
            for (_, _, reply) in planned {
                outbox.push((reply, Err(e.clone())));
            }
            outbox.extend(errors);
            return;
        }
        let mut reset_tables: Vec<String> = Vec::new();
        let mut touched_tables: Vec<String> = Vec::new();
        let mut has_ddl = false;
        for rec in &recs {
            match *rec {
                WalRecord::CreateTable(sc) => {
                    reset_tables.push(sc.name.clone());
                    has_ddl = true;
                }
                WalRecord::DropTable(n) | WalRecord::Truncate(n) => {
                    reset_tables.push(n.clone());
                    has_ddl = true;
                }
                WalRecord::AlterTable(_)
                | WalRecord::CreateView { .. }
                | WalRecord::ReplaceView { .. }
                | WalRecord::DropView { .. }
                | WalRecord::CreateTrigger { .. }
                | WalRecord::DropTrigger { .. }
                | WalRecord::CreateRoutine { .. }
                | WalRecord::DropRoutine { .. }
                | WalRecord::CreateDatabase { .. }
                | WalRecord::DropDatabase { .. }
                | WalRecord::CreateUser(_)
                | WalRecord::DropUser { .. }
                | WalRecord::ReplaceUser(_)
                | WalRecord::SetGlobalIsolation { .. } => has_ddl = true,
                WalRecord::Insert { table, .. }
                | WalRecord::Update { table, .. }
                | WalRecord::Delete { table, .. }
                | WalRecord::Increment { table, .. }
                | WalRecord::AllocateIds { table, .. } => {
                    if !touched_tables.iter().any(|t| t == table) {
                        touched_tables.push(table.clone());
                    }
                }
                WalRecord::Txn(_) => {}
            }
        }
        let incremental = errors.is_empty()
            && !has_ddl
            && reset_tables.is_empty()
            && !planned.is_empty()
            && planned.iter().all(|(rec, _, reply)| {
                matches!(reply, Reply::Callback(_))
                    && matches!(rec, WalRecord::Insert { .. } | WalRecord::Increment { .. })
            });
        if incremental {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            let meta_map = inner.meta.read().unwrap_or_else(|e| e.into_inner());
            let mut callbacks = Vec::with_capacity(planned.len());
            for (rec, payload, reply) in planned {
                let (n, inserted_table, inserted_count) = match rec {
                    WalRecord::Insert { table, rows } => {
                        let sql_len = rows.len() as u64;
                        let _ = st.insert_with_ids_unchecked(&table, rows);
                        (sql_len, Some(table), sql_len)
                    }
                    other => (
                        apply_record_owned(&mut st, other).unwrap_or(0),
                        None,
                        0,
                    ),
                };
                inner
                    .commit_ts
                    .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
                if let Some(table) = inserted_table {
                    let kc = crate::fast_state::table_key(&table);
                    if let Some(meta) = meta_map.get(kc.as_ref()) {
                        meta.row_count
                            .fetch_add(inserted_count, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                let out = reply_result(payload, n);
                if let Reply::Callback(cb) = reply {
                    callbacks.push((cb, Ok(out)));
                }
            }
            drop(meta_map);
            drop(st);
            deliver_acks(inner, callbacks);
            return;
        }
        {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            let mut applied = Vec::with_capacity(planned.len());
            let mut replies_meta: Vec<(JobPayload, Reply)> = Vec::with_capacity(planned.len());
            let mut iter = planned.into_iter().peekable();
            while let Some((rec, payload, reply)) = iter.next() {
                if let WalRecord::Insert { table, rows } = rec {
                    let mut all_rows = rows;
                    let mut group: Vec<(JobPayload, Reply, u64)> =
                        vec![(payload, reply, all_rows.len() as u64)];
                    while matches!(
                        iter.peek(),
                        Some((WalRecord::Insert { table: t, .. }, _, _)) if t == &table
                    ) {
                        if let Some((WalRecord::Insert { rows: r2, .. }, p2, r2id)) = iter.next() {
                            let cnt = r2.len() as u64;
                            all_rows.extend(r2);
                            group.push((p2, r2id, cnt));
                        }
                    }
                    let _ = st.insert_with_ids_unchecked(&table, all_rows);
                    for (p, r, cnt) in group {
                        replies_meta.push((p, r));
                        applied.push(cnt);
                    }
                } else {
                    let n = apply_record_owned(&mut st, rec).unwrap_or(0);
                    applied.push(n);
                    replies_meta.push((payload, reply));
                }
            }
            inner
                .commit_ts
                .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
            if has_ddl {
                refresh_meta(inner, &st);
            } else {
                update_row_counts(inner, &st, &touched_tables);
            }
            drop(st);
            for (idx, (payload, reply)) in replies_meta.into_iter().enumerate() {
                let out = reply_result(payload, applied.get(idx).copied().unwrap_or(0));
                outbox.push((reply, Ok(out)));
            }
        }
        if !reset_tables.is_empty() {
            let mut map = inner
                .auto_allocs
                .write()
                .unwrap_or_else(|e| e.into_inner());
            for t in reset_tables {
                map.remove(&t);
            }
        }
        outbox.extend(errors);
        return;
    }

    // Fallback: validate/append/apply one by one so one bad statement does not
    // fail its neighbours.
    outbox.extend(errors);
    for (rec, payload, reply) in planned {
        let ok = {
            let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
            st.validate_batch_refs(&[&rec])
        };
        if let Err(e) = ok {
            outbox.push((reply, Err(e)));
            continue;
        }
        if let Err(e) = append_batch_refs(wal, &[&rec]) {
            outbox.push((reply, Err(e)));
            continue;
        }
        let n = {
            let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
            let res = match apply_record_owned(&mut st, rec) {
                Ok(n) => n,
                Err(e) => {
                    outbox.push((reply, Err(e)));
                    continue;
                }
            };
            inner
                .commit_ts
                .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
            refresh_meta(inner, &st);
            res
        };
        outbox.push((reply, Ok(reply_result(payload, n))));
    }
}

pub(super) fn process_txn_job(inner: &Arc<Inner>, commits: Vec<TableCommit>, snapshot_ts: u64, reply: Reply, outbox: &mut Outbox) {
    let planned = {
        let st = inner.state.read().unwrap_or_else(|e| e.into_inner());
        st.plan_txn(&commits, snapshot_ts)
    };
    let ops = match planned {
        Err(e) => {
            outbox.push((reply, Err(e)));
            return;
        }
        Ok(ops) => ops,
    };
    let rec = WalRecord::Txn(ops.clone());
    if let Err(e) = append_batch(&inner.wal, std::slice::from_ref(&rec)) {
        outbox.push((reply, Err(e)));
        return;
    }
    let res = {
        let mut st = inner.state.write().unwrap_or_else(|e| e.into_inner());
        let r = st.apply_txn_ops(&ops);
        inner
            .commit_ts
            .store(st.current_ts(), std::sync::atomic::Ordering::Relaxed);
        if r.is_ok() {
            refresh_meta(inner, &st);
        }
        r
    };
    if res.is_ok() {
        sync_auto_allocs(inner, std::slice::from_ref(&rec));
    }
    outbox.push((reply, res.map(|_| OkVal::Unit)));
}

pub(super) fn process_jobs(inner: &Arc<Inner>, jobs: Vec<Job>) {
    let total = jobs.len();
    let mut outbox: Outbox = Vec::with_capacity(total);
    let mut prepared = Vec::with_capacity(total);
    for job in jobs {
        let Job { id, body, payload } = job;
        match body {
            JobBody::Prepared(_)
            | JobBody::PreparedAutoInsert(_)
            | JobBody::UpdateChecked { .. }
            | JobBody::Increment { .. } => {
                prepared.push(Job { id, body, payload });
            }
            JobBody::Txn {
                commits,
                snapshot_ts,
            } => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, &inner.wal, std::mem::take(&mut prepared), &mut outbox);
                }
                let _ = payload;
                process_txn_job(inner, commits, snapshot_ts, id, &mut outbox);
            }
            JobBody::Checkpoint => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, &inner.wal, std::mem::take(&mut prepared), &mut outbox);
                }
                let res = do_checkpoint(inner);
                outbox.push((id, res.map(|_| OkVal::Unit)));
            }
        }
    }
    if !prepared.is_empty() {
        process_prepared_batch(inner, &inner.wal, prepared, &mut outbox);
    }
    let has_sync_reply = outbox.iter().any(|(r, _)| matches!(r, Reply::Id(_)));
    if has_sync_reply {
        // Preserve ordering with any earlier async ACKs before releasing a
        // synchronous result to its waiting connection thread.
        inner.ack_queue.flush();
        for (reply, res) in outbox {
            match reply {
                Reply::Id(id) => {
                    let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
                    cs.results.insert(id, res);
                }
                Reply::Callback(cb) => cb(res),
            }
        }
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        cs.inflight = cs.inflight.saturating_sub(total);
        let closed_done = cs.closed && cs.inflight == 0 && cs.jobs.is_empty();
        drop(cs);
        inner.result_cv.notify_all();
        if closed_done {
            inner.applier_cv.notify_all();
        }
        return;
    }
    let mut callbacks: Vec<(AckFn, SqlResult<OkVal>)> = Vec::new();
    {
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        for (reply, res) in outbox {
            match reply {
                Reply::Id(id) => {
                    cs.results.insert(id, res);
                }
                Reply::Callback(cb) => callbacks.push((cb, res)),
            }
        }
        cs.inflight = cs.inflight.saturating_sub(total);
        drop(cs);
        deliver_acks(inner, callbacks);
        inner.result_cv.notify_all();
        let closed_done = {
            let cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
            cs.closed && cs.inflight == 0 && cs.jobs.is_empty()
        };
        if closed_done {
            inner.applier_cv.notify_all();
        }
    }
}

pub(super) fn enqueue_job(inner: &Arc<Inner>, job: Job) -> SqlResult<()> {
    let wake = {
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        if cs.closed {
            return Err(closed());
        }
        if cs.jobs.is_empty() {
            cs.first_job_at = Some(std::time::Instant::now());
        }
        cs.jobs.push(job);
        cs.inflight += 1;
        let n = cs.jobs.len();
        take_wake(&mut cs, inner.group_target, n)
    };
    if wake {
        inner.applier_cv.notify_one();
    }
    Ok(())
}

pub(super) fn submit_job(inner: &Arc<Inner>, body: JobBody, payload: JobPayload) -> SqlResult<OkVal> {
    let id = {
        let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
        if cs.closed {
            return Err(closed());
        }
        let id = cs.next_id;
        cs.next_id = cs.next_id.wrapping_add(1);
        if cs.jobs.is_empty() {
            cs.first_job_at = Some(std::time::Instant::now());
        }
        cs.jobs.push(Job {
            id: Reply::Id(id),
            body,
            payload,
        });
        cs.inflight += 1;
        let n = cs.jobs.len();
        let wake = take_wake(&mut cs, inner.group_target, n);
        if wake {
            inner.applier_cv.notify_one();
        }
        id
    };
    let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(res) = cs.results.remove(&id) {
            return res;
        }
        cs = inner
            .result_cv
            .wait(cs)
            .unwrap_or_else(|e| e.into_inner());
    }
}

pub(super) fn submit_deferred(
    inner: &Arc<Inner>,
    body: JobBody,
    payload: JobPayload,
    cb: AckFn,
) -> SqlResult<()> {
    if let Some(shard) = select_fast_shard(inner, &body) {
        let job = Job {
            id: Reply::Callback(cb),
            body,
            payload,
        };
        return enqueue_fast(inner, &shard, job);
    }
    let job = Job {
        id: Reply::Callback(cb),
        body,
        payload,
    };
    enqueue_job(inner, job)
}

thread_local! {
    static FAST_SHARD_TLS: std::cell::RefCell<Option<(u64, usize, Rc<FastShardGuard>)>> =
        const { std::cell::RefCell::new(None) };
}
static NEXT_WRITER_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct FastShardGuard(Arc<FastShard>);
impl Drop for FastShardGuard {
    fn drop(&mut self) {
        self.0
            .writer_count
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

fn table_is_shardable(inner: &Arc<Inner>, table: &str) -> bool {
    let kc = crate::fast_state::table_key(table);
    inner
        .meta
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(kc.as_ref())
        .map(|m| m.shardable)
        .unwrap_or(false)
}

fn select_fast_shard(inner: &Arc<Inner>, body: &JobBody) -> Option<Arc<FastShard>> {
    if inner.fast_shards.is_empty() {
        return None;
    }
    let routable = match body {
        JobBody::PreparedAutoInsert(_) => true,
        JobBody::Increment { table, .. } => !table_is_shardable(inner, table),
        _ => false,
    };
    if !routable {
        return None;
    }
    let extras = inner.fast_shards.len();
    let idx = FAST_SHARD_TLS.with(|cell| {
        let mut c = cell.borrow_mut();
        if let Some((sid, idx, _)) = c.as_ref() {
            if *sid == inner.id && *idx < extras {
                return *idx;
            }
        }
        let seq = NEXT_WRITER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let idx = (seq / 2) % extras;
        let shard = inner.fast_shards[idx].clone();
        shard
            .writer_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *c = Some((inner.id, idx, Rc::new(FastShardGuard(shard))));
        idx
    });
    Some(inner.fast_shards[idx].clone())
}

fn enqueue_fast(inner: &Arc<Inner>, shard: &Arc<FastShard>, job: Job) -> SqlResult<()> {
    let target = shard
        .writer_count
        .load(std::sync::atomic::Ordering::Relaxed)
        .clamp(1, inner.group_target);
    let wake = {
        let mut cs = shard.commit.lock().unwrap_or_else(|e| e.into_inner());
        if cs.closed {
            return Err(closed());
        }
        if cs.jobs.is_empty() {
            cs.first_job_at = Some(std::time::Instant::now());
        }
        cs.jobs.push(job);
        cs.inflight += 1;
        let n = cs.jobs.len();
        take_wake(&mut cs, target, n)
    };
    if wake {
        shard.applier_cv.notify_one();
    }
    Ok(())
}

pub(super) fn fast_shard_loop(inner: &Arc<Inner>, shard: &Arc<FastShard>) {
    let mut last_batch_len = 1usize;
    loop {
        let target = shard
            .writer_count
            .load(std::sync::atomic::Ordering::Relaxed)
            .clamp(1, inner.group_target);
        let jobs = {
            let mut cs = shard.commit.lock().unwrap_or_else(|e| e.into_inner());
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            let want_full = target > 1 && last_batch_len >= target;
            cs.want_full = want_full;
            let mut partial_timeout = false;
            while cs.jobs.is_empty() && !cs.closed {
                cs.waiting_empty = true;
                let timeout_us = if want_full { 1500 } else { 2000 };
                let (guard, _) = shard
                    .applier_cv
                    .wait_timeout(cs, std::time::Duration::from_micros(timeout_us))
                    .unwrap_or_else(|e| e.into_inner());
                cs = guard;
                cs.waiting_empty = false;
                if !cs.jobs.is_empty() && want_full && cs.jobs.len() < target {
                    partial_timeout = true;
                }
            }
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            if !partial_timeout && cs.jobs.len() < target {
                let probe_us = inner.group_probe_us;
                let first = cs.first_job_at.unwrap_or_else(std::time::Instant::now);
                let max_deadline =
                    first + std::time::Duration::from_micros(inner.group_window_us);
                let mut probing = last_batch_len <= 1 && cs.jobs.len() <= 1;
                let probe_deadline = if probing {
                    Some(std::time::Instant::now() + std::time::Duration::from_micros(probe_us))
                } else {
                    None
                };
                while cs.jobs.len() < target && !cs.closed {
                    let now = std::time::Instant::now();
                    if now >= max_deadline {
                        break;
                    }
                    let wait_until = if probing && cs.jobs.len() <= 1 {
                        let pd = probe_deadline.unwrap_or(now);
                        if now >= pd {
                            break;
                        }
                        pd.min(max_deadline)
                    } else {
                        probing = false;
                        max_deadline
                    };
                    cs.waiting_batch = true;
                    let (guard, _) = shard
                        .applier_cv
                        .wait_timeout(cs, wait_until - now)
                        .unwrap_or_else(|e| e.into_inner());
                    cs = guard;
                    cs.waiting_batch = false;
                }
            }
            let jobs = std::mem::take(&mut cs.jobs);
            cs.first_job_at = None;
            jobs
        };
        last_batch_len = jobs.len();
        let count = jobs.len();
        let _barrier = inner.barrier.read().unwrap_or_else(|e| e.into_inner());
        inner
            .sharded_writes
            .store(true, std::sync::atomic::Ordering::Release);
        let mut outbox: Outbox = Vec::with_capacity(count);
        process_prepared_batch(inner, &shard.wal, jobs, &mut outbox);
        for (reply, res) in outbox {
            match reply {
                Reply::Callback(cb) => cb(res),
                Reply::Id(id) => {
                    let mut cs = shard.commit.lock().unwrap_or_else(|e| e.into_inner());
                    cs.results.insert(id, res);
                    shard.result_cv.notify_all();
                }
            }
        }
        let closed_done = {
            let mut cs = shard.commit.lock().unwrap_or_else(|e| e.into_inner());
            cs.inflight = cs.inflight.saturating_sub(count);
            let done = cs.closed && cs.inflight == 0 && cs.jobs.is_empty();
            if done {
                shard.result_cv.notify_all();
                shard.applier_cv.notify_all();
            }
            done
        };
        let _ = closed_done;
    }
}

pub(super) fn applier_loop(inner: &Arc<Inner>) {
    let target = inner.group_target;
    let window_us = inner.group_window_us;
    let mut last_batch_len = 1usize;
    loop {
        let jobs = {
            let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            let want_full = target > 1 && last_batch_len >= target;
            cs.want_full = want_full;
            let mut partial_timeout = false;
            while cs.jobs.is_empty() && !cs.closed {
                cs.waiting_empty = true;
                let timeout_us = if want_full { 1500 } else { 2000 };
                let (guard, _) = inner
                    .applier_cv
                    .wait_timeout(cs, std::time::Duration::from_micros(timeout_us))
                    .unwrap_or_else(|e| e.into_inner());
                cs = guard;
                cs.waiting_empty = false;
                if !cs.jobs.is_empty() && want_full && cs.jobs.len() < target {
                    partial_timeout = true;
                }
            }
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            if !partial_timeout && cs.jobs.len() < target {
                let probe_us = inner.group_probe_us;
                let first = cs.first_job_at.unwrap_or_else(std::time::Instant::now);
                let max_deadline = first + std::time::Duration::from_micros(window_us);
                let mut probing = last_batch_len <= 1 && cs.jobs.len() <= 1;
                let probe_deadline = if probing {
                    Some(std::time::Instant::now() + std::time::Duration::from_micros(probe_us))
                } else {
                    None
                };
                while cs.jobs.len() < target && !cs.closed {
                    let now = std::time::Instant::now();
                    if now >= max_deadline {
                        break;
                    }
                    let wait_until = if probing && cs.jobs.len() <= 1 {
                        let pd = probe_deadline.unwrap_or(now);
                        if now >= pd {
                            break;
                        }
                        pd.min(max_deadline)
                    } else {
                        probing = false;
                        max_deadline
                    };
                    cs.waiting_batch = true;
                    let (guard, _) = inner
                        .applier_cv
                        .wait_timeout(cs, wait_until - now)
                        .unwrap_or_else(|e| e.into_inner());
                    cs = guard;
                    cs.waiting_batch = false;
                }
            }
            let jobs = std::mem::take(&mut cs.jobs);
            cs.first_job_at = None;
            jobs
        };
        last_batch_len = jobs.len();
        if !inner.fast_shards.is_empty() {
            let has_checkpoint = jobs.iter().any(|j| matches!(j.body, JobBody::Checkpoint));
            let guard = inner.barrier.write().unwrap_or_else(|e| e.into_inner());
            if !has_checkpoint
                && inner
                    .sharded_writes
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                let _ = do_checkpoint(inner);
            }
            process_jobs(inner, jobs);
            drop(guard);
        } else {
            process_jobs(inner, jobs);
        }
    }
}
