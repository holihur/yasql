use super::*;

mod subquery;
mod resolve;
mod session;

pub(crate) use subquery::*;
pub(crate) use resolve::*;
pub(crate) use session::*;


fn stmt_is_write(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Insert { .. }
            | Stmt::InsertSelect { .. }
            | Stmt::InsertOnDup { .. }
            | Stmt::Update { .. }
            | Stmt::UpdateJoin { .. }
            | Stmt::Delete { .. }
            | Stmt::DeleteJoin { .. }
            | Stmt::CreateTable { .. }
            | Stmt::CreateTableLike { .. }
            | Stmt::CreateTableAs { .. }
            | Stmt::AlterTable { .. }
            | Stmt::CreateIndex { .. }
            | Stmt::DropIndex { .. }
            | Stmt::DropTable { .. }
            | Stmt::Truncate { .. }
            | Stmt::CreateDatabase { .. }
            | Stmt::DropDatabase { .. }
            | Stmt::CreateUser { .. }
            | Stmt::DropUser { .. }
            | Stmt::Grant { .. }
            | Stmt::Revoke { .. }
            | Stmt::CreateView { .. }
            | Stmt::DropView { .. }
            | Stmt::CreateTrigger { .. }
            | Stmt::DropTrigger { .. }
            | Stmt::CreateRoutine { .. }
            | Stmt::DropRoutine { .. }
    )
}

pub fn execute(storage: &dyn Storage, session: &mut Session, stmt: &Stmt) -> SqlResult<Outcome> {
    let read_only = session.txn_read_only || (session.txn.is_none() && session.read_only);
    if read_only && stmt_is_write(stmt) {
        return Err(MysqlError::new(
            1792,
            "25006",
            "Cannot execute statement in a READ ONLY transaction.",
        ));
    }
    match stmt {
        Stmt::Begin { read_only } => {
            // BEGIN implicitly commits an open transaction (MySQL semantics)
            commit_open(storage, session)?;
            let snap = storage.current_ts();
            let preserve = matches!(
                session.isolation,
                IsolationLevel::RepeatableRead | IsolationLevel::Serializable
            );
            session.txn = Some(txn_with_views(storage, snap, preserve));
            session.txn_read_only = *read_only;
            Ok(Outcome::ok_empty())
        }
        Stmt::Commit => {
            commit_open(storage, session)?;
            session.txn_read_only = false;
            Ok(Outcome::ok_empty())
        }
        Stmt::Rollback => {
            session.close_savepoints(storage);
            if let Some(txn) = session.txn.take() {
                close_txn_read_view(storage, &txn);
                txn.rollback();
            }
            session.txn_read_only = false;
            storage.clear_uncommitted(session.conn_id);
            storage.release_locks(session.conn_id);
            Ok(Outcome::ok_empty())
        }
        Stmt::SavePoint(name) => {
            if let Some(txn) = session.txn.as_ref() {
                let key = name.to_ascii_lowercase();
                if let Some(pos) = session
                    .savepoints
                    .iter()
                    .rposition(|(n, _, _)| n.eq_ignore_ascii_case(&key))
                {
                    let (_, old, _) = session.savepoints.remove(pos);
                    close_txn_read_view(storage, &old);
                }
                let checkpoint = storage.lock_checkpoint(session.conn_id);
                let sp_txn = txn.clone_for_savepoint(storage);
                session.savepoints.push((key, sp_txn, checkpoint));
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::RollbackToSavePoint(name) => {
            let key = name.to_ascii_lowercase();
            if let Some(pos) = session
                .savepoints
                .iter()
                .rposition(|(n, _, _)| n.eq_ignore_ascii_case(&key))
            {
                let restored_base = session.savepoints[pos].1.clone();
                let checkpoint = session.savepoints[pos].2;
                let restored = restored_base.clone_for_savepoint(storage);
                if let Some(old) = session.txn.take() {
                    close_txn_read_view(storage, &old);
                }
                let later: Vec<_> = session.savepoints.split_off(pos + 1);
                for (_, sp, _) in later {
                    close_txn_read_view(storage, &sp);
                }
                session.txn = Some(restored);
                storage.rollback_locks_to(session.conn_id, checkpoint);
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::ReleaseSavePoint(name) => {
            let key = name.to_ascii_lowercase();
            if let Some(pos) = session
                .savepoints
                .iter()
                .rposition(|(n, _, _)| n.eq_ignore_ascii_case(&key))
            {
                let (_, sp, _) = session.savepoints.remove(pos);
                close_txn_read_view(storage, &sp);
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetIsolation { global, level } => {
            let lvl = IsolationLevel::from_mysql(level).ok_or_else(|| {
                MysqlError::new(
                    1231,
                    "42000",
                    format!(
                        "Variable 'transaction_isolation' can't be set to the value of '{}'",
                        level
                    ),
                )
            })?;
            if *global {
                if !is_superuser(session) {
                    return Err(operation_denied(&session.user, "SUPER"));
                }
                storage.set_global_isolation(lvl)?;
            } else {
                if session.txn.is_some() {
                    return Err(MysqlError::new(
                        1568,
                        "25001",
                        "Transaction characteristics can't be changed while a transaction is in progress",
                    ));
                }
                session.isolation = lvl;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetAutocommit(on) => {
            commit_open(storage, session)?;
            session.autocommit = *on;
            Ok(Outcome::ok_empty())
        }
        other => {
            authorize(storage, session, other)?;
            let _dirty_guard = if session.isolation == IsolationLevel::ReadUncommitted {
                Some(DirtyViewGuard::install(session.conn_id))
            } else {
                None
            };
            // With autocommit=0 the driver expects statement changes to stay
            // open until COMMIT/ROLLBACK (ORMs rely on this).
            let is_dml = matches!(
                other,
                Stmt::Insert { .. }
                    | Stmt::Update { .. }
                    | Stmt::Delete { .. }
                    | Stmt::Select(_)
                    | Stmt::ShowTables { .. }
                    | Stmt::ShowDatabases
                    | Stmt::ShowVariables { .. }
                    | Stmt::ShowWarnings
                    | Stmt::ShowIndex { .. }
                    | Stmt::ShowStatus { .. }
                    | Stmt::ShowCharacterSet { .. }
                    | Stmt::ShowCollation { .. }
                    | Stmt::ShowCreateTable { .. }
                    | Stmt::Describe { .. }
            );
            if !session.autocommit && is_dml && session.txn.is_none() {
                let snap = storage.current_ts();
                let preserve = matches!(
                    session.isolation,
                    IsolationLevel::RepeatableRead | IsolationLevel::Serializable
                );
                session.txn = Some(txn_with_views(storage, snap, preserve));
            }
            // DDL implicitly commits in MySQL, so it never runs inside a txn
            let is_ddl = matches!(
                other,
                Stmt::CreateTable { .. }
                    | Stmt::AlterTable { .. }
                    | Stmt::CreateIndex { .. }
                    | Stmt::DropIndex { .. }
                    | Stmt::DropTable { .. }
                    | Stmt::Truncate { .. }
                    | Stmt::CreateView { .. }
                    | Stmt::DropView { .. }
                    | Stmt::CreateTrigger { .. }
                    | Stmt::DropTrigger { .. }
                    | Stmt::CreateRoutine { .. }
                    | Stmt::DropRoutine { .. }
                    | Stmt::CreateDatabase { .. }
                    | Stmt::DropDatabase { .. }
                    | Stmt::CreateUser { .. }
                    | Stmt::DropUser { .. }
                    | Stmt::Grant { .. }
                    | Stmt::Revoke { .. }
            );
            if is_ddl && session.txn.is_some() {
                commit_open(storage, session)?;
            }

            // Autocommit DML on a table with triggers runs in an implicit
            // transaction so a failing trigger rolls back the whole statement.
            if session.txn.is_none() && session.autocommit {
                if let Some(tbl) = dml_table_name(other) {
                    let qual = if tbl.contains('.') {
                        tbl.to_string()
                    } else {
                        format!("{}.{}", session.db_name(), tbl)
                    };
                    if storage.needs_implicit_txn(&qual) {
                        let snap = storage.current_ts();
                        let preserve = matches!(
                            session.isolation,
                            IsolationLevel::RepeatableRead | IsolationLevel::Serializable
                        );
                        let mut txn = txn_with_views(storage, snap, preserve);
                        let result = {
                            let mut access = TxnAccess {
                                txn: &mut txn,
                                storage,
                                db: session.db_name().to_string(),
                            };
                            execute_with(&mut access, session, other)
                        };
                        let final_result = match result {
                            Ok(outcome) => {
                                let committed = txn.commits().and_then(|commits| {
                                    if commits.is_empty() {
                                        Ok(())
                                    } else {
                                        storage.commit_txn(&commits, snap)
                                    }
                                });
                                match committed {
                                    Ok(()) => Ok(outcome),
                                    Err(e) => Err(e),
                                }
                            }
                            Err(e) => Err(e),
                        };
                        close_txn_read_view(storage, &txn);
                        storage.clear_uncommitted(session.conn_id);
                        storage.release_locks(session.conn_id);
                        return final_result;
                    }
                }
            }

            if let Some(mut txn) = session.txn.take() {
                // READ COMMITTED / READ UNCOMMITTED get a fresh read view for
                // every statement while preserving local uncommitted writes.
                // RR/SERIALIZABLE locking reads use a temporary current-read
                // view so the transaction snapshot remains stable afterwards.
                let permanent_rebase = matches!(
                    session.isolation,
                    IsolationLevel::ReadCommitted | IsolationLevel::ReadUncommitted
                );
                let locking_select = matches!(
                    other,
                    Stmt::Select(sel) if sel.lock.is_some()
                );
                let plain_select = matches!(
                    other,
                    Stmt::Select(sel) if sel.lock.is_none()
                );
                let temporary_rr_read = locking_select && !permanent_rebase;
                let mut restore_txn: Option<Txn> = None;
                let mut temp_write_view: Option<u64> = None;
                let mut plain_restore: Option<(Txn, u64)> = None;
                if permanent_rebase {
                    let new_ts = storage.current_ts();
                    if new_ts > txn.snapshot_ts() {
                        let saved_dirty = yasql_storage_api::dirty_view_conn();
                        yasql_storage_api::set_dirty_view_conn(None);
                        let rebase_result = txn.rebase_write_snapshot(storage, new_ts);
                        yasql_storage_api::set_dirty_view_conn(saved_dirty);
                        rebase_result?;
                    }
                } else if locking_select {
                    let new_ts = storage.current_ts();
                    if new_ts > txn.snapshot_ts() {
                        let original = txn.clone();
                        let new_view = storage.open_read_view(new_ts);
                        let saved_dirty = yasql_storage_api::dirty_view_conn();
                        yasql_storage_api::set_dirty_view_conn(None);
                        let rebase_result = txn.rebase_read_committed(storage, new_ts);
                        yasql_storage_api::set_dirty_view_conn(saved_dirty);
                        if let Err(e) = rebase_result {
                            storage.close_read_view(new_view);
                            session.txn = Some(original);
                            return Err(e);
                        }
                        txn.set_read_view(new_ts, new_view);
                        restore_txn = Some(original);
                        temp_write_view = Some(new_view);
                    }
                } else if plain_select
                    && txn.preserve_consistent()
                    && txn.consistent_snapshot_ts() < txn.snapshot_ts()
                {
                    let consistent_ts = txn.consistent_snapshot_ts();
                    let temp_view = storage.open_read_view(consistent_ts);
                    let temp_txn = match txn.consistent_clone(storage, temp_view) {
                        Ok(t) => t,
                        Err(e) => {
                            storage.close_read_view(temp_view);
                            session.txn = Some(txn);
                            return Err(e);
                        }
                    };
                    let original = std::mem::replace(&mut txn, temp_txn);
                    plain_restore = Some((original, temp_view));
                }
                let _ = temporary_rr_read;
                let trigger_dml = dml_table_name(other)
                    .map(|tbl| {
                        let qual = if tbl.contains('.') {
                            tbl.to_string()
                        } else {
                            format!("{}.{}", session.db_name(), tbl)
                        };
                        storage.needs_implicit_txn(&qual)
                    })
                    .unwrap_or(false);
                let backup = if trigger_dml { Some(txn.clone()) } else { None };
                let result = {
                    let mut access = TxnAccess {
                        txn: &mut txn,
                        storage,
                        db: session.db_name().to_string(),
                    };
                    execute_with(&mut access, session, other)
                };
                if let Err(ref e) = result {
                    if e.code == 1213 {
                        let conn = session.conn_id;
                        if let Some(view) = temp_write_view.take() {
                            storage.close_read_view(view);
                        }
                        if let Some(original) = restore_txn.take() {
                            close_txn_read_view(storage, &original);
                        }
                        if let Some((original, temp_view)) = plain_restore.take() {
                            storage.close_read_view(temp_view);
                            close_txn_read_view(storage, &original);
                        } else if restore_txn.is_none() {
                            close_txn_read_view(storage, &txn);
                        } else {
                            // temp_write_view path already closed the temp view;
                            // shared consistent view was closed with original.
                        }
                        session.close_savepoints(storage);
                        txn.rollback();
                        storage.clear_uncommitted(conn);
                        storage.release_locks(conn);
                        return result;
                    }
                    if let Some(b) = backup {
                        txn = b;
                    }
                }
                if let Some((original, temp_view)) = plain_restore.take() {
                    storage.close_read_view(temp_view);
                    txn = original;
                }
                if let Some(original) = restore_txn.take() {
                    if let Some(view) = temp_write_view.take() {
                        storage.close_read_view(view);
                    }
                    txn = original;
                }
                if session.txn.is_none() {
                    if let Ok(commits) = txn.commits() {
                        storage.set_uncommitted(session.conn_id, &commits);
                    }
                    session.txn = Some(txn);
                }
                result
            } else {
                let mut access = StoreAccess {
                    storage,
                    db: session.db_name().to_string(),
                };
                let result = execute_with(&mut access, session, other);
                let may_hold_locks = match other {
                    Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. } => true,
                    Stmt::Select(sel) => {
                        sel.lock.is_some()
                            || session.isolation == IsolationLevel::Serializable
                    }
                    _ => false,
                };
                if may_hold_locks && access.locks_active() {
                    storage.release_locks(session.conn_id);
                }
                result
            }
        }
    }
}
