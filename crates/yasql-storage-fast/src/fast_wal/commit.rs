use super::*;
use super::record::*;
use super::engine_core::*;
/// Process a batch of prepared single-statement / optimistic-update jobs with
/// one WAL append+fsync when the whole batch validates.
pub(super) fn process_prepared_batch(inner: &Arc<Inner>, jobs: Vec<Job>, outbox: &mut Outbox) {
    let job_count = jobs.len();
    let mut planned: Vec<(WalRecord, JobPayload, Reply)> = Vec::with_capacity(job_count);
    let mut errors: Vec<(Reply, SqlResult<OkVal>)> = Vec::new();
    let valid = {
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
                    planned.push((rec, job.payload, job.id));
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
        if let Err(e) = append_batch_refs(&inner.wal, &recs) {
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
            inner.ack_queue.push_callbacks(callbacks);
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
        if let Err(e) = append_batch_refs(&inner.wal, &[&rec]) {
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
            JobBody::Prepared(_) | JobBody::UpdateChecked { .. } | JobBody::Increment { .. } => {
                prepared.push(Job { id, body, payload });
            }
            JobBody::Txn {
                commits,
                snapshot_ts,
            } => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, std::mem::take(&mut prepared), &mut outbox);
                }
                let _ = payload;
                process_txn_job(inner, commits, snapshot_ts, id, &mut outbox);
            }
            JobBody::Checkpoint => {
                if !prepared.is_empty() {
                    process_prepared_batch(inner, std::mem::take(&mut prepared), &mut outbox);
                }
                let res = do_checkpoint(inner);
                outbox.push((id, res.map(|_| OkVal::Unit)));
            }
        }
    }
    if !prepared.is_empty() {
        process_prepared_batch(inner, prepared, &mut outbox);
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
        if !callbacks.is_empty() {
            inner.ack_queue.push_callbacks(callbacks);
        }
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
    let job = Job {
        id: Reply::Callback(cb),
        body,
        payload,
    };
    enqueue_job(inner, job)
}

pub(super) fn applier_loop(inner: &Arc<Inner>) {
    let target = inner.group_target;
    let window_us = inner.group_window_us;
    let mut last_batch_single = true;
    loop {
        let jobs = {
            let mut cs = inner.commit.lock().unwrap_or_else(|e| e.into_inner());
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            while cs.jobs.is_empty() && !cs.closed {
                cs.waiting_empty = true;
                let (guard, _) = inner
                    .applier_cv
                    .wait_timeout(cs, std::time::Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                cs = guard;
                cs.waiting_empty = false;
            }
            if cs.jobs.is_empty() && cs.closed {
                return;
            }
            if cs.jobs.len() < target {
                let probe_us = inner.group_probe_us;
                let first = cs.first_job_at.unwrap_or_else(std::time::Instant::now);
                let max_deadline = first + std::time::Duration::from_micros(window_us);
                let mut probing = last_batch_single && cs.jobs.len() <= 1;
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
        last_batch_single = jobs.len() <= 1;
        process_jobs(inner, jobs);
    }
}
