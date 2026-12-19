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
            let view = storage.open_read_view(snap);
            session.txn = Some(Txn::with_read_view(snap, view));
            session.txn_read_only = *read_only;
            Ok(Outcome::ok_empty())
        }
        Stmt::Commit => {
            commit_open(storage, session)?;
            session.txn_read_only = false;
            Ok(Outcome::ok_empty())
        }
        Stmt::Rollback => {
            session.savepoints.clear();
            if let Some(txn) = session.txn.take() {
                let snap = txn.snapshot_ts();
                let view_id = txn.read_view_id();
                txn.rollback();
                if view_id != 0 {
                    storage.close_read_view(view_id);
                } else {
                    storage.unregister_snapshot(snap);
                }
            }
            session.txn_read_only = false;
            storage.clear_uncommitted(session.conn_id);
            storage.release_locks(session.conn_id);
            Ok(Outcome::ok_empty())
        }
        Stmt::SavePoint(name) => {
            if let Some(txn) = session.txn.as_ref() {
                let key = name.to_ascii_lowercase();
                let checkpoint = storage.lock_checkpoint(session.conn_id);
                session.savepoints.retain(|(n, _, _)| !n.eq_ignore_ascii_case(&key));
                session.savepoints.push((key, txn.clone(), checkpoint));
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
                let txn = session.savepoints[pos].1.clone();
                let checkpoint = session.savepoints[pos].2;
                session.txn = Some(txn);
                session.savepoints.truncate(pos + 1);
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
                session.savepoints.remove(pos);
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
                let view = storage.open_read_view(snap);
                session.txn = Some(Txn::with_read_view(snap, view));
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
                        let view = storage.open_read_view(snap);
                        let mut txn = Txn::with_read_view(snap, view);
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
                        storage.close_read_view(view);
                        storage.clear_uncommitted(session.conn_id);
                        storage.release_locks(session.conn_id);
                        return final_result;
                    }
                }
            }

            if let Some(mut txn) = session.txn.take() {
                // READ COMMITTED / READ UNCOMMITTED get a fresh read view for
                // every statement while preserving local uncommitted writes.
                let locking_read = match other {
                    Stmt::Select(sel) => {
                        sel.lock.is_some()
                            || session.isolation == IsolationLevel::Serializable
                    }
                    _ => false,
                };
                if locking_read
                    || matches!(
                        session.isolation,
                        IsolationLevel::ReadCommitted | IsolationLevel::ReadUncommitted
                    )
                {
                    let new_ts = storage.current_ts();
                    if new_ts > txn.snapshot_ts() {
                        let old_ts = txn.snapshot_ts();
                        let old_view = txn.read_view_id();
                        let new_view = storage.open_read_view(new_ts);
                        let saved_dirty = yasql_storage_api::dirty_view_conn();
                        yasql_storage_api::set_dirty_view_conn(None);
                        let rebase_result = txn.rebase_read_committed(storage, new_ts);
                        yasql_storage_api::set_dirty_view_conn(saved_dirty);
                        if let Err(e) = rebase_result {
                            storage.close_read_view(new_view);
                            session.txn = Some(txn);
                            return Err(e);
                        }
                        txn.set_read_view(new_ts, new_view);
                        if old_view != 0 {
                            storage.close_read_view(old_view);
                        } else {
                            storage.unregister_snapshot(old_ts);
                        }
                    }
                }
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
                        txn.rollback();
                        storage.clear_uncommitted(conn);
                        storage.release_locks(conn);
                        return result;
                    }
                    if let Some(b) = backup {
                        txn = b;
                    }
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
