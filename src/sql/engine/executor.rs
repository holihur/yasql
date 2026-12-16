use super::*;

pub fn execute(storage: &dyn Storage, session: &mut Session, stmt: &Stmt) -> SqlResult<Outcome> {
    match stmt {
        Stmt::Begin => {
            // BEGIN implicitly commits an open transaction (MySQL semantics)
            commit_open(storage, session)?;
            let snap = storage.current_ts();
            storage.register_snapshot(snap);
            session.txn = Some(Txn::with_snapshot(snap));
            Ok(Outcome::ok_empty())
        }
        Stmt::Commit => {
            commit_open(storage, session)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::Rollback => {
            if let Some(txn) = session.txn.take() {
                let snap = txn.snapshot_ts();
                txn.rollback();
                storage.unregister_snapshot(snap);
            }
            storage.clear_uncommitted(session.conn_id);
            storage.release_locks(session.conn_id);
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
                    | Stmt::ShowCreateTable { .. }
                    | Stmt::Describe { .. }
            );
            if !session.autocommit && is_dml && session.txn.is_none() {
                let snap = storage.current_ts();
                storage.register_snapshot(snap);
                session.txn = Some(Txn::with_snapshot(snap));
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
                        storage.register_snapshot(snap);
                        let mut txn = Txn::with_snapshot(snap);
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
                        storage.unregister_snapshot(snap);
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
                        let old = txn.snapshot_ts();
                        storage.register_snapshot(new_ts);
                        let saved_dirty = crate::storage::dirty_view_conn();
                        crate::storage::set_dirty_view_conn(None);
                        let rebase_result = txn.rebase_read_committed(storage, new_ts);
                        crate::storage::set_dirty_view_conn(saved_dirty);
                        if let Err(e) = rebase_result {
                            storage.unregister_snapshot(new_ts);
                            session.txn = Some(txn);
                            return Err(e);
                        }
                        storage.unregister_snapshot(old);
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

pub(crate) fn expr_has_subquery(e: &Expr) -> bool {
    match e {
        Expr::Subquery(_) | Expr::InSubquery { .. } => true,
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) => false,
        Expr::Row(items) => items.iter().any(expr_has_subquery),
        Expr::Bin(l, _, r) => expr_has_subquery(l) || expr_has_subquery(r),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            expr_has_subquery(x)
        }
        Expr::Window {
            func,
            partition_by,
            order_by,
            ..
        } => {
            expr_has_subquery(func)
                || partition_by.iter().any(expr_has_subquery)
                || order_by.iter().any(|(e, _)| expr_has_subquery(e))
        }
        Expr::Like(a, b, _) => expr_has_subquery(a) || expr_has_subquery(b),
        Expr::In(a, list, _) => expr_has_subquery(a) || list.iter().any(expr_has_subquery),
        Expr::Between(a, b, c, _) => {
            expr_has_subquery(a) || expr_has_subquery(b) || expr_has_subquery(c)
        }
        Expr::Func(_, args) => args.iter().any(expr_has_subquery),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            operand.as_ref().map(|x| expr_has_subquery(x)).unwrap_or(false)
                || whens
                    .iter()
                    .any(|(c, v)| expr_has_subquery(c) || expr_has_subquery(v))
                || default.as_ref().map(|x| expr_has_subquery(x)).unwrap_or(false)
        }
    }
}

pub(crate) fn select_has_subquery(sel: &SelectStmt) -> bool {
    sel.items.iter().any(|it| match it {
        SelectItem::Expr(e, _) => expr_has_subquery(e),
        _ => false,
    }) || sel.group_by.iter().any(expr_has_subquery)
        || sel.having.as_ref().map(expr_has_subquery).unwrap_or(false)
        || sel.filter.as_ref().map(expr_has_subquery).unwrap_or(false)
        || sel
            .joins
            .iter()
            .any(|j| j.on.as_ref().map(expr_has_subquery).unwrap_or(false))
        || sel.ctes.iter().any(|c| select_has_subquery(&c.query))
        || sel.left_branch.as_deref().map(select_has_subquery).unwrap_or(false)
        || sel.set_ops.iter().any(|b| select_has_subquery(&b.stmt))
}

pub(crate) fn stmt_has_subquery(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Select(sel) => select_has_subquery(sel),
        Stmt::Insert { rows, .. } => {
            rows.iter().any(|r| r.iter().any(expr_has_subquery))
        }
        Stmt::Update { sets, filter, .. } => {
            sets.iter().any(|(_, e)| expr_has_subquery(e))
                || filter.as_ref().map(expr_has_subquery).unwrap_or(false)
        }
        Stmt::Delete { filter, .. } => {
            filter.as_ref().map(expr_has_subquery).unwrap_or(false)
        }
        _ => false,
    }
}

/// Fold every subquery in the statement into the values it produces.
pub(crate) fn resolve_statement(
    access: &mut dyn TableAccess,
    session: &mut Session,
    stmt: &Stmt,
) -> SqlResult<Stmt> {
    let empty: VirtualMap = HashMap::new();
    Ok(match stmt {
        Stmt::Select(sel) => Stmt::Select(resolve_select(access, session, sel, &empty)?),
        Stmt::InsertOnDup { table, columns, rows, updates } => {
            let mut out_rows = Vec::new();
            for row in rows {
                out_rows.push(
                    row.iter()
                        .map(|e| resolve_expr(access, session, e, &empty))
                        .collect::<SqlResult<Vec<_>>>()?,
                );
            }
            let mut out_up = Vec::new();
            for (n, e) in updates {
                out_up.push((n.clone(), resolve_expr(access, session, e, &empty)?));
            }
            Stmt::InsertOnDup {
                table: table.clone(),
                columns: columns.clone(),
                rows: out_rows,
                updates: out_up,
            }
        }
        Stmt::InsertSelect { table, columns, query } => Stmt::InsertSelect {
            table: table.clone(),
            columns: columns.clone(),
            query: Box::new(resolve_select(access, session, query, &empty)?),
        },
        Stmt::Insert {
            table,
            columns,
            rows,
        } => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut r = Vec::with_capacity(row.len());
                for e in row {
                    r.push(resolve_expr(access, session, e, &empty)?);
                }
                out.push(r);
            }
            Stmt::Insert {
                table: table.clone(),
                columns: columns.clone(),
                rows: out,
            }
        }
        Stmt::Update {
            table,
            sets,
            filter,
        } => {
            let mut out = Vec::with_capacity(sets.len());
            for (name, e) in sets {
                out.push((name.clone(), resolve_expr(access, session, e, &empty)?));
            }
            let filter = match filter {
                Some(f) => Some(resolve_expr(access, session, f, &empty)?),
                None => None,
            };
            Stmt::Update {
                table: table.clone(),
                sets: out,
                filter,
            }
        }
        Stmt::Delete {
            table,
            filter,
            order_by,
            limit,
        } => Stmt::Delete {
            table: table.clone(),
            filter: match filter {
                Some(f) => Some(resolve_expr(access, session, f, &empty)?),
                None => None,
            },
            order_by: order_by.clone(),
            limit: *limit,
        },
        other => other.clone(),
    })
}

fn select_has_unqualified_column(sel: &SelectStmt) -> bool {
    sel.items.iter().any(|it| match it {
        SelectItem::Col(n) => !n.contains('.'),
        SelectItem::Expr(Expr::Col(n), _) => !n.contains('.'),
        _ => false,
    })
}

fn duplicate_table_error(sel: &SelectStmt, q: &str) -> MysqlError {
    if select_has_unqualified_column(sel) {
        MysqlError::new(1052, "23000", "Column in field list is ambiguous".to_string())
    } else {
        MysqlError::new(1066, "42000", format!("Not unique table/alias: '{}'", q))
    }
}

pub(crate) fn resolve_select(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer: &VirtualMap,
) -> SqlResult<SelectStmt> {
    // Duplicate table names/aliases in the same FROM/JOIN scope are errors.
    let mut seen_tables: HashSet<String> = HashSet::new();
    let check_dups = !in_derived();
    if let Some(t) = &sel.table {
        let q = sel
            .table_alias
            .clone()
            .unwrap_or_else(|| qualify_table_name(session, t))
            .to_ascii_lowercase();
        if !seen_tables.insert(q.clone()) && check_dups {
            return Err(duplicate_table_error(sel, &q));
        }
    } else if let Some(a) = &sel.table_alias {
        seen_tables.insert(a.to_ascii_lowercase());
    }
    for j in &sel.joins {
        let q = j
            .alias
            .clone()
            .unwrap_or_else(|| qualify_table_name(session, &j.table))
            .to_ascii_lowercase();
        if !seen_tables.insert(q.clone()) && check_dups {
            return Err(duplicate_table_error(sel, &q));
        }
    }
    let mut virtuals = outer.clone();
    let mut ctes = Vec::with_capacity(sel.ctes.len());
    for cte in &sel.ctes {
        let q = resolve_select(access, session, &cte.query, &virtuals)?;
        let resolved_cte = Cte {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            query: q,
            recursive: cte.recursive,
        };
        // Materialise so CTE names are visible to later CTEs and to
        // subqueries resolved while folding the main query.
        let vt = if resolved_cte.recursive {
            eval_recursive_cte(access, session, &resolved_cte, &virtuals)?
        } else {
            let out = exec_select_query(access, session, &resolved_cte.query, &virtuals)?;
            outcome_to_virtual(out, &cte.columns)?
        };
        virtuals.insert(cte.name.to_ascii_lowercase(), vt);
        ctes.push(resolved_cte);
    }
    let mut items = Vec::with_capacity(sel.items.len());
    for item in &sel.items {
        items.push(match item {
            SelectItem::Expr(e, alias) => {
                SelectItem::Expr(resolve_expr(access, session, e, &virtuals)?, alias.clone())
            }
            other => other.clone(),
        });
    }
    let mut group_by = Vec::with_capacity(sel.group_by.len());
    for g in &sel.group_by {
        group_by.push(resolve_expr(access, session, g, &virtuals)?);
    }
    let having = match &sel.having {
        Some(h) => Some(resolve_expr(access, session, h, &virtuals)?),
        None => None,
    };
    let filter = match &sel.filter {
        Some(f) => Some(resolve_expr(access, session, f, &virtuals)?),
        None => None,
    };
    let mut joins = Vec::with_capacity(sel.joins.len());
    for join in &sel.joins {
        joins.push(crate::sql::ast::JoinClause {
            kind: join.kind,
            natural: join.natural,
            table: join.table.clone(),
            alias: join.alias.clone(),
            on: match &join.on {
                Some(e) => Some(resolve_expr(access, session, e, &virtuals)?),
                None => None,
            },
            using: join.using.clone(),
        });
    }
    let mut set_ops = Vec::with_capacity(sel.set_ops.len());
    for branch in &sel.set_ops {
        set_ops.push(SetBranch {
            op: branch.op,
            all: branch.all,
            stmt: resolve_select(access, session, &branch.stmt, &virtuals)?,
        });
    }
    let left_branch = match &sel.left_branch {
        Some(lb) => Some(Box::new(resolve_select(access, session, lb, &virtuals)?)),
        None => None,
    };
    Ok(SelectStmt {
        ctes,
        set_ops,
        left_branch,
        items,
        distinct: sel.distinct,
        table: sel.table.clone(),
        derived: match &sel.derived {
            Some(d) => Some(Box::new(resolve_select(access, session, d, &virtuals)?)),
            None => None,
        },
        values: match &sel.values {
            Some(vs) => Some(
                vs.iter()
                    .map(|r| r.iter().map(|e| resolve_expr(access, session, e, &virtuals)).collect::<SqlResult<Vec<_>>>())
                    .collect::<SqlResult<Vec<_>>>()?,
            ),
            None => None,
        },
        table_alias: sel.table_alias.clone(),
        table_alias_cols: sel.table_alias_cols.clone(),
        joins,
        filter,
        order: sel.order.clone(),
        limit: sel.limit,
        offset: sel.offset,
        limit_param: sel.limit_param,
        offset_param: sel.offset_param,
        group_by,
        having,
        into: sel.into.clone(),
        lock: sel.lock,
    })
}

thread_local! {
    static OUTER_SCOPES: std::cell::RefCell<Vec<(Vec<Column>, Vec<Value>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) struct OuterScopeGuard;

impl OuterScopeGuard {
    pub(crate) fn push(cols: &[Column], row: &[Value]) -> OuterScopeGuard {
        OUTER_SCOPES.with(|scopes| {
            scopes.borrow_mut().push((cols.to_vec(), row.to_vec()));
        });
        OuterScopeGuard
    }
}

impl Drop for OuterScopeGuard {
    fn drop(&mut self) {
        OUTER_SCOPES.with(|scopes| {
            scopes.borrow_mut().pop();
        });
    }
}

pub(crate) fn find_outer_column_def(name: &str) -> SqlResult<Option<Column>> {
    OUTER_SCOPES.with(|scopes| {
        let scopes = scopes.borrow();
        for (cols, _rows) in scopes.iter().rev() {
            match resolve_column(cols, name) {
                Ok(idx) => return Ok(Some(cols[idx].clone())),
                Err(e) if e.code == 1052 => return Err(e),
                _ => {}
            }
        }
        Ok(None)
    })
}

pub(crate) fn lookup_outer_value(name: &str) -> SqlResult<Option<Value>> {
    OUTER_SCOPES.with(|scopes| {
        let scopes = scopes.borrow();
        for (cols, rows) in scopes.iter().rev() {
            match resolve_column(cols, name) {
                Ok(idx) => return Ok(Some(rows.get(idx).cloned().unwrap_or(Value::Null))),
                Err(e) if e.code == 1052 => return Err(e),
                _ => {}
            }
        }
        Ok(None)
    })
}

pub(crate) fn resolve_expr(
    access: &mut dyn TableAccess,
    session: &mut Session,
    e: &Expr,
    virtuals: &VirtualMap,
) -> SqlResult<Expr> {
    match e {
        Expr::Subquery(sel) => {
            match run_subquery_outcome(access, session, sel, virtuals) {
                Ok((cols, rows)) => {
                    if cols.len() != 1 {
                        return Ok(Expr::Subquery(sel.clone()));
                    }
                    if rows.len() > 1 {
                        return Ok(Expr::Subquery(sel.clone()));
                    }
                    let v = rows
                        .into_iter()
                        .next()
                        .and_then(|mut r| {
                            if r.is_empty() {
                                None
                            } else {
                                Some(r.remove(0))
                            }
                        })
                        .unwrap_or(Value::Null);
                    Ok(Expr::Lit(v))
                }
                // Missing column may be an outer reference: keep the subquery
                // in the AST and evaluate it per row at runtime.
                Err(e) if e.code == 1054 || e.code == 1146 => Ok(Expr::Subquery(sel.clone())),
                Err(e) => Err(e),
            }
        }
        Expr::InSubquery { lhs, sub, negated } => {
            let lhs_orig = lhs.clone();
            let lhs = Box::new(resolve_expr(access, session, lhs, virtuals)?);
            let row_lhs = matches!(&*lhs_orig, Expr::Row(_) | Expr::Subquery(_));
            match run_subquery_outcome(access, session, sub, virtuals) {
                Ok((cols, rows)) if cols.len() == 1 && !row_lhs => Ok(Expr::In(
                    lhs,
                    rows.into_iter()
                        .map(|mut r| Expr::Lit(if r.is_empty() { Value::Null } else { r.remove(0) }))
                        .collect(),
                    *negated,
                )),
                Ok(_) => Ok(Expr::InSubquery {
                    lhs,
                    sub: sub.clone(),
                    negated: *negated,
                }),
                Err(e) if e.code == 1054 || e.code == 1146 || e.code == 1241 => Ok(Expr::InSubquery {
                    lhs,
                    sub: sub.clone(),
                    negated: *negated,
                }),
                Err(e) => Err(e),
            }
        }
        Expr::Func(name, args) if name.eq_ignore_ascii_case("EXISTS") => {
            if let Some(Expr::Subquery(sel)) = args.first() {
                match run_subquery_outcome(access, session, sel, virtuals) {
                    Ok((_cols, rows)) => {
                        return Ok(Expr::Lit(Value::Int(if rows.is_empty() { 0 } else { 1 })));
                    }
                    Err(e) if e.code == 1054 || e.code == 1146 => {
                        return Ok(Expr::Func(
                            name.clone(),
                            vec![Expr::Subquery(sel.clone())],
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
            let args = args
                .iter()
                .map(|a| resolve_expr(access, session, a, virtuals))
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(Expr::Func(name.clone(), args))
        }
        Expr::Func(name, args) => {
            let args = args
                .iter()
                .map(|a| resolve_expr(access, session, a, virtuals))
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(Expr::Func(name.clone(), args))
        }
        Expr::Bin(l, op, r) => Ok(Expr::Bin(
            Box::new(resolve_expr(access, session, l, virtuals)?),
            *op,
            Box::new(resolve_expr(access, session, r, virtuals)?),
        )),
        Expr::Not(x) => Ok(Expr::Not(Box::new(resolve_expr(access, session, x, virtuals)?))),
        Expr::Neg(x) => Ok(Expr::Neg(Box::new(resolve_expr(access, session, x, virtuals)?))),
        Expr::IsNull(x, n) => Ok(Expr::IsNull(
            Box::new(resolve_expr(access, session, x, virtuals)?),
            *n,
        )),
        Expr::Like(a, b, n) => Ok(Expr::Like(
            Box::new(resolve_expr(access, session, a, virtuals)?),
            Box::new(resolve_expr(access, session, b, virtuals)?),
            *n,
        )),
        Expr::In(a, list, n) => {
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                out.push(resolve_expr(access, session, item, virtuals)?);
            }
            Ok(Expr::In(
                Box::new(resolve_expr(access, session, a, virtuals)?),
                out,
                *n,
            ))
        }
        Expr::Between(a, b, c, n) => Ok(Expr::Between(
            Box::new(resolve_expr(access, session, a, virtuals)?),
            Box::new(resolve_expr(access, session, b, virtuals)?),
            Box::new(resolve_expr(access, session, c, virtuals)?),
            *n,
        )),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            let operand = match operand {
                Some(o) => Some(Box::new(resolve_expr(access, session, o, virtuals)?)),
                None => None,
            };
            let mut out = Vec::with_capacity(whens.len());
            for (c, v) in whens {
                out.push((
                    resolve_expr(access, session, c, virtuals)?,
                    resolve_expr(access, session, v, virtuals)?,
                ));
            }
            let default = match default {
                Some(d) => Some(Box::new(resolve_expr(access, session, d, virtuals)?)),
                None => None,
            };
            Ok(Expr::Case {
                operand,
                whens: out,
                default,
            })
        }
        Expr::Cast(x, ty) => Ok(Expr::Cast(
            Box::new(resolve_expr(access, session, x, virtuals)?),
            *ty,
        )),
        Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } => {
            let func = Box::new(resolve_expr(access, session, func, virtuals)?);
            let partition_by = partition_by
                .iter()
                .map(|e| resolve_expr(access, session, e, virtuals))
                .collect::<SqlResult<Vec<_>>>()?;
            let order_by = order_by
                .iter()
                .map(|(e, a)| Ok((resolve_expr(access, session, e, virtuals)?, *a)))
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(Expr::Window {
                func,
                partition_by,
                order_by,
                frame: frame.clone(),
            })
        }
        other => Ok(other.clone()),
    }
}

/// Execute a subquery and return its full result set (columns + rows).
pub(crate) fn run_subquery_outcome(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    virtuals: &VirtualMap,
) -> SqlResult<(Vec<Column>, Vec<Vec<Value>>)> {
    let sel = resolve_select(access, session, sel, virtuals)?;
    match exec_select_query(access, session, &sel, virtuals)? {
        Outcome::Rows { columns, rows } => Ok((columns, rows)),
        _ => Ok((Vec::new(), Vec::new())),
    }
}

pub(crate) fn eval_scalar_subquery(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer_cols: &[Column],
    outer_row: &[Value],
) -> SqlResult<Value> {
    let _guard = OuterScopeGuard::push(outer_cols, outer_row);
    let (cols, rows) = run_subquery_outcome(access, session, sel, &current_virtuals())?;
    if cols.len() != 1 {
        return Err(MysqlError::new(
            1241,
            "21000",
            "Operand should contain 1 column(s)",
        ));
    }
    if rows.len() > 1 {
        return Err(MysqlError::new(
            1242,
            "21000",
            "Subquery returns more than 1 row",
        ));
    }
    Ok(rows
        .into_iter()
        .next()
        .and_then(|mut r| if r.is_empty() { None } else { Some(r.remove(0)) })
        .unwrap_or(Value::Null))
}

pub(crate) fn eval_in_subquery(
    access: &mut dyn TableAccess,
    session: &mut Session,
    lhs: &Expr,
    sub: &SelectStmt,
    negated: bool,
    outer_cols: &[Column],
    outer_row: &[Value],
) -> SqlResult<Value> {
    if matches!(lhs, Expr::Row(_) | Expr::Subquery(_)) {
        let lrow = eval_row_operand(access, session, lhs, outer_cols, outer_row)?;
        let _guard = OuterScopeGuard::push(outer_cols, outer_row);
        let (cols, rows) = run_subquery_outcome(access, session, sub, &current_virtuals())?;
        let Some(lrow) = lrow else {
            return Ok(Value::Null);
        };
        if cols.len() != lrow.len() {
            return Err(MysqlError::new(
                1241,
                "21000",
                "Operand should contain 1 column(s)",
            ));
        }
        let mut saw_null = false;
        let mut found = false;
        for row in rows {
            let mut all_eq = true;
            let mut has_null = false;
            for (a, b) in lrow.iter().zip(row.iter()) {
                if a.is_null() || b.is_null() {
                    has_null = true;
                } else if cmp_values(a, b) != Some(Ordering::Equal) {
                    all_eq = false;
                    break;
                }
            }
            if all_eq && !has_null {
                found = true;
                break;
            }
            if all_eq && has_null {
                saw_null = true;
            }
        }
        let result = if found {
            !negated
        } else if saw_null {
            return Ok(Value::Null);
        } else {
            negated
        };
        return Ok(Value::Int(result as i64));
    }
    let lv = eval_expr(access, lhs, outer_cols, outer_row, session)?;
    let _guard = OuterScopeGuard::push(outer_cols, outer_row);
    let (cols, rows) = run_subquery_outcome(access, session, sub, &current_virtuals())?;
    if cols.len() != 1 {
        return Err(MysqlError::new(
            1241,
            "21000",
            "Operand should contain 1 column(s)",
        ));
    }
    if lv.is_null() {
        return Ok(Value::Null);
    }
    let mut saw_null = false;
    let mut found = false;
    for row in rows {
        let v = row.into_iter().next().unwrap_or(Value::Null);
        if v.is_null() {
            saw_null = true;
            continue;
        }
        if cmp_values(&lv, &v) == Some(Ordering::Equal) {
            found = true;
            break;
        }
    }
    let result = if found {
        !negated
    } else if saw_null {
        return Ok(Value::Null);
    } else {
        negated
    };
    Ok(Value::Int(result as i64))
}

pub(crate) fn eval_exists_subquery(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer_cols: &[Column],
    outer_row: &[Value],
) -> SqlResult<Value> {
    let _guard = OuterScopeGuard::push(outer_cols, outer_row);
    let (_cols, rows) = run_subquery_outcome(access, session, sel, &current_virtuals())?;
    Ok(Value::Int(if rows.is_empty() { 0 } else { 1 }))
}

/// Commit whatever transaction is open, if any.
pub(crate) fn commit_open(storage: &dyn Storage, session: &mut Session) -> SqlResult<()> {
    if let Some(txn) = session.txn.take() {
        let snap = txn.snapshot_ts();
        let conn = session.conn_id;
        let result = (|| -> SqlResult<()> {
            let commits = txn.commits()?;
            if !commits.is_empty() {
                storage.commit_txn(&commits, snap)?;
            }
            Ok(())
        })();
        storage.unregister_snapshot(snap);
        storage.clear_uncommitted(conn);
        storage.release_locks(conn);
        result?;
    }
    Ok(())
}

pub(crate) struct DirtyViewGuard;

impl DirtyViewGuard {
    fn install(conn: u32) -> DirtyViewGuard {
        crate::storage::set_dirty_view_conn(Some(conn));
        DirtyViewGuard
    }
}

impl Drop for DirtyViewGuard {
    fn drop(&mut self) {
        crate::storage::set_dirty_view_conn(None);
    }
}

pub(crate) fn lock_wait_ms(session: &Session) -> u64 {
    session.lock_wait_timeout_secs.saturating_mul(1000)
}

pub(crate) fn lock_table_for(
    access: &dyn TableAccess,
    session: &Session,
    table: &str,
    mode: DbLockMode,
) -> SqlResult<()> {
    access.lock_table(session.conn_id, table, mode, lock_wait_ms(session))
}

pub(crate) fn lock_row_for(
    access: &dyn TableAccess,
    session: &Session,
    table: &str,
    row: RowId,
    mode: DbLockMode,
) -> SqlResult<()> {
    access.lock_row(session.conn_id, table, row, mode, lock_wait_ms(session))
}

const SQL_MODES: &[&str] = &[
    "REAL_AS_FLOAT", "PIPES_AS_CONCAT", "ANSI_QUOTES", "IGNORE_SPACE",
    "ONLY_FULL_GROUP_BY", "NO_UNSIGNED_SUBTRACTION", "NO_DIR_IN_CREATE",
    "POSTGRESQL", "ORACLE", "MSSQL", "DB2", "MAXDB", "NO_KEY_OPTIONS",
    "NO_TABLE_OPTIONS", "NO_FIELD_OPTIONS", "MYSQL323", "MYSQL40", "ANSI",
    "NO_AUTO_VALUE_ON_ZERO", "NO_BACKSLASH_ESCAPES", "STRICT_TRANS_TABLES",
    "STRICT_ALL_TABLES", "NO_ZERO_IN_DATE", "NO_ZERO_DATE", "ALLOW_INVALID_DATES",
    "ERROR_FOR_DIVISION_BY_ZERO", "TRADITIONAL", "NO_AUTO_CREATE_USER",
    "HIGH_NOT_PRECEDENCE", "NO_ENGINE_SUBSTITUTION", "PAD_CHAR_TO_FULL_LENGTH",
    "TIME_TRUNCATE_FRACTIONAL",
];

fn is_known_system_var(key: &str) -> bool {
    matches!(
        key,
        "version" | "version_comment" | "character_set_server" | "character_set_client"
            | "character_set_connection" | "character_set_results" | "character_set_database"
            | "character_set_filesystem" | "collation_server" | "collation_connection"
            | "collation_database" | "max_allowed_packet" | "autocommit" | "sql_mode"
            | "lower_case_table_names" | "transaction_isolation" | "tx_isolation"
            | "transaction_read_only" | "innodb_lock_wait_timeout" | "hostname" | "port"
            | "server_id" | "wait_timeout" | "interactive_timeout" | "net_write_timeout"
            | "net_read_timeout" | "sql_select_limit" | "time_zone" | "system_time_zone"
            | "init_connect" | "socket" | "datadir" | "basedir" | "query_cache_size"
            | "auto_increment_increment" | "sql_auto_is_null" | "sql_safe_updates"
            | "sql_notes" | "foreign_key_checks" | "unique_checks" | "tx_read_only"
            | "max_connections" | "net_buffer_length" | "protocol_version" | "server_port"
            | "have_ssl" | "ssl_cipher" | "version_compile_machine" | "version_compile_os"
            | "default_storage_engine" | "storage_engine" | "join_complexity_limit"
            | "delayed_insert_limit" | "default_table_encryption" | "lc_messages"
            | "cte_max_recursion_depth" | "innodb_autoinc_lock_mode"
            | "innodb_adaptive_hash_index" | "allow_ddl_in_prepared_statements"
            | "max_statement_time" | "core_file" | "transaction_alloc_block_size"
            | "default_week_format" | "div_precision_increment" | "group_concat_max_len"
            | "max_error_count" | "max_sp_recursion_depth" | "optimizer_switch"
            | "read_only" | "super_read_only" | "require_row_format"
            | "default_password_lifetime" | "character_set_charset"
            | "sql_quote_show_create" | "sql_buffer_result" | "sql_big_selects"
            | "sql_log_off" | "sql_require_primary_key" | "sql_generate_invisible_primary_key"
            | "session_track_gtids" | "session_track_schema" | "session_track_state_change"
            | "session_track_system_variables" | "session_track_transaction_info"
            | "lock_wait_timeout" | "gtid_purged" | "gtid_mode" | "enforce_gtid_consistency"
            | "note_verbosity" | "old_character_set_client" | "old_character_set_results"
            | "old_collation_connection" | "old_sql_mode" | "old_sql_notes"
            | "old_time_zone" | "old_unique_checks" | "old_foreign_key_checks"
            | "lock_warnings"
    )
}

fn apply_system_var(
    session: &mut Session,
    key: &str,
    value: Option<Value>,
) -> SqlResult<()> {
    if matches!(
        key,
        "core_file"
            | "version"
            | "version_comment"
            | "have_ssl"
            | "innodb_autoinc_lock_mode"
    ) {
        return Err(MysqlError::new(
            1238,
            "HY000",
            format!("Variable '{}' is a read only variable", key),
        ));
    }
    if !is_known_system_var(key) && !session.system_vars.contains_key(key) {
        return Err(MysqlError::new(
            1193,
            "HY000",
            format!("Unknown system variable '{}'", key),
        ));
    }
    let Some(v) = value else {
        if key == "sql_mode" {
            session.sql_mode = "ONLY_FULL_GROUP_BY".to_string();
        }
        session.system_vars.remove(key);
        return Ok(());
    };
    if key == "sql_mode" {
        if !matches!(v, Value::Str(_)) {
            return Err(MysqlError::new(
                1231,
                "42000",
                format!("Variable 'sql_mode' can't be set to the value of '{}'", v.to_text().unwrap_or_default()),
            ));
        }
        let Some(text) = v.to_text() else {
            return Err(MysqlError::new(
                1231,
                "42000",
                "Variable 'sql_mode' can't be set to the value of ''",
            ));
        };
        let mut tokens: Vec<&str> = Vec::new();
        for raw in text.split(',') {
            let t = raw.trim();
            if t.is_empty() { continue; }
            let up = SQL_MODES.iter().find(|m| m.eq_ignore_ascii_case(t));
            let Some(canon) = up else {
                return Err(MysqlError::new(
                    1265,
                    "HY000",
                    format!("Variable 'sql_mode' can't be set to the value of '{}'", text),
                ));
            };
            tokens.push(canon);
        }
        tokens.sort_by_key(|t| SQL_MODES.iter().position(|m| m == t).unwrap_or(usize::MAX));
        tokens.dedup();
        let joined = tokens.join(",");
        session.sql_mode = joined.clone();
        session.system_vars.insert(key.to_string(), Value::Str(joined));
        return Ok(());
    }
    if key == "innodb_adaptive_hash_index" {
        let ok = match &v {
            Value::Int(i) => *i == 0 || *i == 1,
            Value::Double(d) => *d == 0.0 || *d == 1.0,
            Value::Decimal(d, s) => *d == 0 || *d == 10i128.pow(*s as u32),
            Value::Str(s) => matches!(s.to_ascii_uppercase().as_str(), "ON" | "OFF" | "TRUE" | "FALSE" | "0" | "1"),
            _ => false,
        };
        if !ok {
            return Err(MysqlError::new(
                1231,
                "42000",
                format!("Variable 'innodb_adaptive_hash_index' can't be set to the value of '{}'", v.to_text().unwrap_or_default()),
            ));
        }
        let on = v.as_i64().unwrap_or_else(|| if matches!(&v, Value::Str(s) if s.eq_ignore_ascii_case("ON") || s.eq_ignore_ascii_case("TRUE")) { 1 } else { 0 });
        session.system_vars.insert(key.to_string(), Value::Int(on));
        return Ok(());
    }
    if key == "autocommit" {
        let on = v.as_i64().unwrap_or(0) != 0;
        session.autocommit = on;
        session.system_vars.insert(key.to_string(), Value::Int(on as i64));
        return Ok(());
    }
    if key == "innodb_lock_wait_timeout" {
        let secs = v.as_i64().unwrap_or(50).max(0) as u64;
        session.lock_wait_timeout_secs = secs;
    }
    session.system_vars.insert(key.to_string(), v);
    Ok(())
}

pub(crate) fn execute_with(
    access: &mut dyn TableAccess,
    session: &mut Session,
    stmt: &Stmt,
) -> SqlResult<Outcome> {
    // Uncorrelated subqueries are evaluated up-front and folded into literals,
    // so the rest of the executor never sees them. Statements without any
    // subquery skip the AST copy entirely.
    let resolved;
    let stmt = if stmt_has_subquery(stmt) {
        resolved = resolve_statement(access, session, stmt)?;
        &resolved
    } else {
        stmt
    };

    match stmt {
        Stmt::CreateTable {
            name,
            if_not_exists,
            columns,
            uniques,
            indexes,
            foreign_keys,
            comment,
        } => exec_create_table(
            access,
            session,
            name,
            *if_not_exists,
            columns,
            uniques,
            indexes,
            foreign_keys,
            comment,
        ),
        Stmt::CreateTableLike {
            name,
            if_not_exists,
            like,
        } => exec_create_table_like(access, session, name, *if_not_exists, like),
        Stmt::CreateTableAs {
            name,
            if_not_exists,
            query,
        } => exec_create_table_as(access, session, name, *if_not_exists, query),
        Stmt::AlterTable {
            table,
            add_foreign_keys,
            drop_foreign_keys,
            column_ops,
            comment,
        } => exec_alter_table(
            access,
            session,
            table,
            add_foreign_keys,
            drop_foreign_keys,
            column_ops,
            comment.as_deref(),
        ),
        Stmt::CreateIndex {
            name,
            table,
            columns,
            unique,
        } => exec_create_index(access, session, name, table, columns, *unique),
        Stmt::DropIndex { name, table } => exec_drop_index(access, session, name, table),
        Stmt::CreateDatabase {
            name,
            if_not_exists,
        } => {
            access.create_database(name, *if_not_exists)?;
            Ok(Outcome::ok(1, 0))
        }
        Stmt::DropDatabase { name, if_exists } => {
            access.drop_database(name, *if_exists)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::CreateUser {
            name,
            host,
            password,
            if_not_exists,
        } => exec_create_user(access, name, host, password, *if_not_exists),
        Stmt::DropUser { users, if_exists } => exec_drop_user(access, users, *if_exists),
        Stmt::Grant {
            privileges,
            db,
            table,
            user,
            host,
            grant_option,
            identified_by,
        } => exec_grant(
            access,
            privileges,
            db,
            table,
            user,
            host,
            *grant_option,
            identified_by,
        ),
        Stmt::Revoke {
            privileges,
            db,
            table,
            user,
            host,
        } => exec_revoke(access, privileges, db, table, user, host),
        Stmt::ShowGrants { user, host } => {
            exec_show_grants(access, session, user.as_deref(), host.as_deref())
        }
        Stmt::DropTable { names, if_exists } => {
            for name in names {
                exec_drop_table(access, session, name, *if_exists, names)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::TableMaintenance { op, tables } => {
            let mut rows = Vec::new();
            for t in tables {
                let schema = require_schema(&*access, t, session)?;
                let display = format!("{}.{}", session.db_name(), schema.name);
                if op == "optimize" {
                    rows.push(vec![
                        Value::Str(display.clone()),
                        Value::Str(op.clone()),
                        Value::Str("note".to_string()),
                        Value::Str(
                            "Table does not support optimize, doing recreate + analyze instead"
                                .to_string(),
                        ),
                    ]);
                }
                rows.push(vec![
                    Value::Str(display),
                    Value::Str(op.clone()),
                    Value::Str("status".to_string()),
                    Value::Str("OK".to_string()),
                ]);
            }
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Op", DataType::VarChar(16)),
                    Column::new("Msg_type", DataType::VarChar(16)),
                    Column::new("Msg_text", DataType::Text),
                ],
                rows,
            })
        }
        Stmt::Truncate { name } => {
            access.touch(name)?;
            let target_q = qualify_table_name(session, name);
            for t in access.all_tables() {
                for fk in &t.foreign_keys {
                    if fk.ref_table.eq_ignore_ascii_case(&target_q) {
                        return Err(MysqlError::new(
                            1701,
                            "42000",
                            format!(
                                "Cannot truncate a table referenced in a foreign key constraint (`{}`, CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({}))",
                                t.name,
                                fk.name,
                                fk_cols_sql(&fk.columns),
                                split_table(&fk.ref_table).1,
                                fk_cols_sql(&fk.ref_columns)
                            ),
                        ));
                    }
                }
            }
            access.truncate(name)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::Insert {
            table,
            columns,
            rows,
        } => exec_insert(access, session, table, columns, rows),
        Stmt::InsertOnDup {
            table,
            columns,
            rows,
            updates,
        } => exec_insert_on_dup(access, session, table, columns, rows, updates),
        Stmt::InsertSelect {
            table,
            columns,
            query,
        } => {
            let cv = current_virtuals();
            let resolved = resolve_select(access, session, query, &cv)?;
            let out = exec_select_query(access, session, &resolved, &cv)?;
            let Outcome::Rows { rows, .. } = out else {
                return Err(MysqlError::new(1105, "HY000", "query did not return rows"));
            };
            let row_exprs: Vec<Vec<Expr>> = rows
                .into_iter()
                .map(|r| r.into_iter().map(Expr::Lit).collect())
                .collect();
            exec_insert(access, session, table, columns, &row_exprs)
        }
        Stmt::Select(sel) => exec_select(access, session, sel),
        Stmt::Update {
            table,
            sets,
            filter,
        } => exec_update(access, session, table, sets, filter),
        Stmt::UpdateJoin {
            table,
            alias,
            joins,
            sets,
            filter,
        } => exec_update_join(access, session, table, alias.as_deref(), joins, sets, filter),
        Stmt::Delete {
            table,
            filter,
            order_by,
            limit,
        } => exec_delete(access, session, table, filter, order_by, *limit),
        Stmt::DeleteJoin {
            targets,
            table,
            alias,
            joins,
            filter,
        } => exec_delete_join(access, session, targets, table, alias.as_deref(), joins, filter),
        Stmt::ShowTables { db, like, full, filter } => {
            let mut out = exec_show_tables(access, session, db.as_deref(), like.as_deref(), *full)?;
            if let (Some(f), Outcome::Rows { columns, rows }) = (filter, &mut out) {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    if eval_bool(access, f, columns, &row, session)? {
                        kept.push(row);
                    }
                }
                *rows = kept;
            }
            Ok(out)
        }
        Stmt::ShowRoutineStatus { kind, like, filter } => {
            let _ = (kind, like, filter);
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Db", DataType::VarChar(64)),
                    Column::new("Name", DataType::VarChar(64)),
                    Column::new("Type", DataType::VarChar(16)),
                    Column::new("Definer", DataType::VarChar(128)),
                    Column::new("Modified", DataType::DateTime),
                    Column::new("Created", DataType::DateTime),
                    Column::new("Security_type", DataType::VarChar(16)),
                    Column::new("Comment", DataType::VarChar(255)),
                    Column::new("character_set_client", DataType::VarChar(32)),
                    Column::new("collation_connection", DataType::VarChar(32)),
                    Column::new("Database_Collation", DataType::VarChar(32)),
                ],
                rows: Vec::new(),
            })
        }
        Stmt::ShowPlugins => Ok(Outcome::Rows {
            columns: vec![
                Column::new("Name", DataType::VarChar(64)),
                Column::new("Status", DataType::VarChar(16)),
                Column::new("Type", DataType::VarChar(32)),
                Column::new("Library", DataType::VarChar(64)),
                Column::new("License", DataType::VarChar(64)),
            ],
            rows: Vec::new(),
        }),
        Stmt::ShowCreateDatabase { name } => {
            if !access.database_exists(name) {
                return Err(MysqlError::new(
                    1049,
                    "42000",
                    format!("Unknown database '{}'", name),
                ));
            }
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Database", DataType::VarChar(64)),
                    Column::new("Create Database", DataType::Text),
                ],
                rows: vec![vec![
                    Value::Str(name.clone()),
                    Value::Str(format!(
                        "CREATE DATABASE `{}` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_bin */",
                        name
                    )),
                ]],
            })
        }
        Stmt::ShowTableStatus { db, like, filter } => {
            let target_db = db.clone().unwrap_or_else(|| session.db_name().to_string());
            if !target_db.eq_ignore_ascii_case("information_schema")
                && !access.database_exists(&target_db)
            {
                return Err(MysqlError::new(
                    1049,
                    "42000",
                    format!("Unknown database '{}'", target_db),
                ));
            }
            let columns = vec![
                Column::new("Name", DataType::VarChar(64)),
                Column::new("Engine", DataType::VarChar(32)),
                Column::new("Version", DataType::VarChar(10)),
                Column::new("Row_format", DataType::VarChar(16)),
                Column::new("Rows", DataType::BigInt),
                Column::new("Avg_row_length", DataType::BigInt),
                Column::new("Data_length", DataType::BigInt),
                Column::new("Max_data_length", DataType::BigInt),
                Column::new("Index_length", DataType::BigInt),
                Column::new("Data_free", DataType::BigInt),
                Column::new("Auto_increment", DataType::BigInt),
                Column::new("Create_time", DataType::DateTime),
                Column::new("Update_time", DataType::DateTime),
                Column::new("Check_time", DataType::DateTime),
                Column::new("Collation", DataType::VarChar(64)),
                Column::new("Checksum", DataType::BigInt),
                Column::new("Create_options", DataType::VarChar(64)),
                Column::new("Comment", DataType::VarChar(255)),
            ];
            let mut rows = Vec::new();
            for t in access.all_tables() {
                let (tdb, tname) = split_table(&t.name);
                if !tdb.unwrap_or("").eq_ignore_ascii_case(&target_db) {
                    continue;
                }
                if let Some(pat) = like.as_deref() {
                    if !like_match(tname, pat) {
                        continue;
                    }
                }
                let row = vec![
                    Value::Str(tname.to_string()),
                    Value::Str("InnoDB".to_string()),
                    Value::Str("10".to_string()),
                    Value::Str("Dynamic".to_string()),
                    Value::Int(access.table_row_count(&t.name) as i64),
                    Value::Int(0),
                    Value::Int(16384),
                    Value::Int(0),
                    Value::Int(0),
                    Value::Int(0),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Str("utf8mb4_0900_bin".to_string()),
                    Value::Null,
                    Value::Str(String::new()),
                    Value::Str(t.comment.clone()),
                ];
                if let Some(f) = filter {
                    if !eval_bool(access, f, &columns, &row, session)? {
                        continue;
                    }
                }
                rows.push(row);
            }
            Ok(Outcome::Rows { columns, rows })
        }
        Stmt::ShowDatabases => {
            let mut dbs = access.list_databases();
            dbs.push("information_schema".to_string());
            dbs.sort();
            dbs.dedup();
            let viewer = if is_superuser(session) {
                None
            } else {
                current_user_def(&*access, session)
            };
            let rows = dbs
                .into_iter()
                .filter(|db| {
                    is_superuser(session)
                        || db.eq_ignore_ascii_case("information_schema")
                        || viewer
                            .as_ref()
                            .map(|u| user_can_see_db(u, db))
                            .unwrap_or(false)
                })
                .map(|db| vec![Value::Str(db)])
                .collect();
            Ok(Outcome::Rows {
                columns: vec![Column::new("Database", DataType::VarChar(64))],
                rows,
            })
        }
        Stmt::ShowWarnings => Ok(Outcome::Rows {
            columns: show_warnings_columns(),
            rows: Vec::new(),
        }),
        Stmt::ShowVariables { like, filter } => {
            let mut out = exec_show_variables(
                like.as_deref(),
                &session.sql_mode,
                session.isolation,
                session.lock_wait_timeout_secs,
            )?;
            if let Outcome::Rows { rows, .. } = &mut out {
                for row in rows.iter_mut() {
                    if let Some(Value::Str(name)) = row.first() {
                        let key = name.to_ascii_lowercase();
                        if let Some(v) = session.system_vars.get(&key) {
                            let txt = match (&key[..], v) {
                                ("innodb_adaptive_hash_index" | "autocommit", Value::Int(0)) => "OFF".to_string(),
                                ("innodb_adaptive_hash_index" | "autocommit", Value::Int(_)) => "ON".to_string(),
                                (_, Value::Null) => String::new(),
                                (_, val) => val.to_text().unwrap_or_default(),
                            };
                            if row.len() > 1 {
                                row[1] = Value::Str(txt);
                            }
                        }
                    }
                }
            }
            if let (Some(f), Outcome::Rows { columns, rows }) = (filter, &mut out) {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    if eval_bool(access, f, columns, &row, session)? {
                        kept.push(row);
                    }
                }
                *rows = kept;
            }
            Ok(out)
        }
        Stmt::ShowCreateTable { name } => {
            if access.view(name).is_some() {
                return exec_show_create_view(access, session, name);
            }
            let schema = require_schema(&*access, name, session)?;
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Create Table", DataType::Text),
                ],
                rows: vec![vec![
                    Value::Str(schema.name.clone()),
                    Value::Str(render_create_table(&schema)),
                ]],
            })
        }
        Stmt::Describe { name, full, db, like, filter } => {
            let lookup_name = match db {
                Some(d) => format!("{}.{}", d, name),
                None => name.clone(),
            };
            access.touch(&lookup_name)?;
            let mut schema = require_schema(&*access, &lookup_name, session)?;
            schema.name = name.clone();
            let mut out = if *full {
                show_full_columns_outcome(&schema)
            } else {
                describe_outcome(&schema)
            };
            if let Outcome::Rows { columns, rows } = &mut out {
                if let Some(pat) = like.as_deref() {
                    let pl = pat.to_ascii_lowercase();
                    rows.retain(|r| {
                        r.first()
                            .and_then(|v| v.to_text())
                            .map(|n| like_match(&n.to_ascii_lowercase(), &pl))
                            .unwrap_or(false)
                    });
                }
                if let Some(f) = filter {
                    let mut kept = Vec::with_capacity(rows.len());
                    for row in rows.drain(..) {
                        if eval_bool(access, f, columns, &row, session)? {
                            kept.push(row);
                        }
                    }
                    *rows = kept;
                }
            }
            Ok(out)
        }
        Stmt::ShowIndex { name, db, filter } => {
            let mut out = if db
                .as_deref()
                .map(|d| d.eq_ignore_ascii_case("information_schema"))
                .unwrap_or(false)
            {
                let cols = vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Non_unique", DataType::Int),
                    Column::new("Key_name", DataType::VarChar(64)),
                    Column::new("Seq_in_index", DataType::Int),
                    Column::new("Column_name", DataType::VarChar(64)),
                    Column::new("Collation", DataType::VarChar(1)),
                    Column::new("Cardinality", DataType::BigInt),
                    Column::new("Sub_part", DataType::BigInt),
                    Column::new("Packed", DataType::VarChar(10)),
                    Column::new("Null", DataType::VarChar(3)),
                    Column::new("Index_type", DataType::VarChar(16)),
                    Column::new("Comment", DataType::VarChar(255)),
                    Column::new("Index_comment", DataType::VarChar(255)),
                    Column::new("Visible", DataType::VarChar(3)),
                    Column::new("Expression", DataType::VarChar(255)),
                ];
                Outcome::Rows { columns: cols, rows: Vec::new() }
            } else if let Some(d) = db.as_deref() {
                let full = format!("{}.{}", d, name);
                let mut schema = require_schema(&*access, &full, session)?;
                schema.name = name.clone();
                show_index_outcome(&schema)
            } else {
                let schema = require_schema(&*access, name, session)?;
                show_index_outcome(&schema)
            };
            if let (Some(f), Outcome::Rows { columns, rows }) = (filter, &mut out) {
                fn lower_expr(e: &Expr) -> Expr {
                    match e {
                        Expr::Lit(Value::Str(s)) => Expr::Lit(Value::Str(s.to_ascii_lowercase())),
                        Expr::Bin(l, op, r) => Expr::Bin(
                            Box::new(lower_expr(l)),
                            *op,
                            Box::new(lower_expr(r)),
                        ),
                        Expr::Not(x) => Expr::Not(Box::new(lower_expr(x))),
                        Expr::In(a, list, n) => Expr::In(
                            Box::new(lower_expr(a)),
                            list.iter().map(lower_expr).collect(),
                            *n,
                        ),
                        other => other.clone(),
                    }
                }
                let lowered_f = lower_expr(f);
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows.drain(..) {
                    let lrow: Vec<Value> = row
                        .iter()
                        .map(|v| match v {
                            Value::Str(s) => Value::Str(s.to_ascii_lowercase()),
                            other => other.clone(),
                        })
                        .collect();
                    if eval_bool(access, &lowered_f, columns, &lrow, session)? {
                        kept.push(row);
                    }
                }
                *rows = kept;
            }
            Ok(out)
        }
        Stmt::ShowStatus { like, filter } => {
            let mut rows: Vec<Vec<Value>> = vec![
                ("Aborted_clients", "0"),
                ("Aborted_connects", "0"),
                ("Bytes_received", "0"),
                ("Bytes_sent", "0"),
                ("Com_stmt_close", "0"),
                ("Com_stmt_execute", "0"),
                ("Com_stmt_fetch", "0"),
                ("Com_stmt_prepare", "0"),
                ("Com_stmt_reprepare", "0"),
                ("Com_stmt_reset", "0"),
                ("Com_stmt_send_long_data", "0"),
                ("Ssl_cipher", ""),
            ]
            .into_iter()
            .map(|(n, v)| vec![Value::Str(n.to_string()), Value::Str(v.to_string())])
            .collect();
            for (name, value) in access.stats() {
                rows.push(vec![
                    Value::Str(name),
                    Value::Str(value.to_string()),
                ]);
            }
            for (name, value) in crate::error_analysis::status_rows() {
                rows.push(vec![Value::Str(name), Value::Str(value)]);
            }
            let columns = vec![
                Column::new("Variable_name", DataType::VarChar(64)),
                Column::new("Value", DataType::VarChar(1024)),
            ];
            if let Some(pat) = like.as_deref() {
                let pl = pat.to_ascii_lowercase();
                rows.retain(|r| {
                    r.first()
                        .and_then(|v| v.to_text())
                        .map(|n| like_match(&n.to_ascii_lowercase(), &pl))
                        .unwrap_or(false)
                });
            }
            if let Some(f) = filter {
                let mut kept = Vec::with_capacity(rows.len());
                for row in rows {
                    if eval_bool(access, f, &columns, &row, session)? {
                        kept.push(row);
                    }
                }
                rows = kept;
            }
            rows.sort_by(|a, b| {
                let an = a.first().and_then(|v| v.to_text()).unwrap_or_default();
                let bn = b.first().and_then(|v| v.to_text()).unwrap_or_default();
                an.to_ascii_lowercase().cmp(&bn.to_ascii_lowercase())
            });
            Ok(Outcome::Rows { columns, rows })
        }
        Stmt::Use { db } => {
            if !access.database_exists(db) {
                return Err(MysqlError::new(
                    1049,
                    "42000",
                    format!("Unknown database '{}'", db),
                ));
            }
            if !is_superuser(session) {
                let allowed = current_user_def(&*access, session)
                    .map(|u| user_can_see_db(&u, db))
                    .unwrap_or(false);
                if !allowed {
                    return Err(db_denied(&session.user, db));
                }
            }
            session.db = db.clone();
            Ok(Outcome::ok_empty())
        }
        Stmt::CreateView {
            name,
            or_replace,
            columns,
            query: _,
            query_sql,
        } => exec_create_view(access, session, name, *or_replace, columns, query_sql),
        Stmt::DropView { names, if_exists } => {
            for name in names {
                let exists = access.view(name).is_some();
                if !exists {
                    if *if_exists {
                        continue;
                    }
                    return Err(MysqlError::new(
                        1051,
                        "42S02",
                        format!("Unknown table '{}'", name),
                    ));
                }
                access.drop_view(name)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::ShowCreateView { name } => exec_show_create_view(access, session, name),
        Stmt::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => exec_create_trigger(access, session, name, table, timing, event, body_sql),
        Stmt::DropTrigger { name, if_exists } => match access.drop_trigger(name) {
            Ok(()) => Ok(Outcome::ok_empty()),
            Err(e) if *if_exists && (e.code == 1360 || e.code == 1051) => Ok(Outcome::ok_empty()),
            Err(e) => Err(e),
        },
        Stmt::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => exec_create_routine(access, session, name, kind, params_sql, returns_sql, body_sql),
        Stmt::DropRoutine {
            name,
            kind,
            if_exists,
        } => match access.drop_routine(name, kind) {
            Ok(()) => Ok(Outcome::ok_empty()),
            Err(e) if *if_exists && e.code == 1305 => Ok(Outcome::ok_empty()),
            Err(e) => Err(e),
        },
        Stmt::Call { name, args } => exec_call(access, session, name, args),
        Stmt::PrepareSql { name, source } => {
            let v = eval_expr(access, source, &[], &[], session)?;
            if v.is_null() {
                return Err(MysqlError::new(
                    1064,
                    "42000",
                    "syntax error at position 5 near 'NULL'",
                ));
            }
            let sql = v.to_text().unwrap_or_default().trim().to_string();
            let lower = sql.to_ascii_lowercase();
            let allow_ddl = session
                .system_vars
                .get("allow_ddl_in_prepared_statements")
                .map(|v| v.as_i64().unwrap_or(0) != 0)
                .unwrap_or(false);
            if !allow_ddl {
                for bad in [
                    "create event",
                    "alter event",
                    "drop event",
                    "create procedure",
                    "drop procedure",
                    "create function",
                    "drop function",
                    "create trigger",
                    "drop trigger",
                ] {
                    if lower.starts_with(bad) {
                        return Err(MysqlError::new(
                            1295,
                            "HY000",
                            "This command is not supported in the prepared statement protocol yet",
                        ));
                    }
                }
            }
            let _ = parser::parse_with_params(&sql)?;
            session.prepared_sql.insert(name.clone(), sql);
            Ok(Outcome::ok_empty())
        }
        Stmt::ExecuteSql { name, using } => {
            let Some(sql) = session.prepared_sql.get(name).cloned() else {
                return Err(MysqlError::new(
                    1243,
                    "HY000",
                    format!("Unknown prepared statement handler ({}) given to EXECUTE", name),
                ));
            };
            let (stmt, nparams) = parser::parse_with_params(&sql)?;
            if using.len() < nparams as usize {
                return Err(MysqlError::new(
                    1210,
                    "HY000",
                    format!("bind variable not provided: 'v{}'", using.len() + 1),
                ));
            }
            if using.len() > nparams as usize {
                return Err(MysqlError::new(
                    1210,
                    "HY000",
                    format!(
                        "invalid arguments. expected: {}, found: {}",
                        nparams,
                        using.len()
                    ),
                ));
            }
            let mut vals: Vec<Value> = Vec::with_capacity(nparams as usize);
            for e in using.iter().take(nparams as usize) {
                vals.push(eval_expr(access, e, &[], &[], session)?);
            }
            let bound = crate::sql::bind::bind(&stmt, &vals)?;
            execute_with(access, session, &bound)
        }
        Stmt::DeallocatePrepare { name } => {
            if session.prepared_sql.remove(name).is_none() {
                return Err(MysqlError::new(
                    1243,
                    "HY000",
                    format!("Unknown prepared statement handler ({}) given to DEALLOCATE PREPARE", name),
                ));
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetUserVar { name, expr } => {
            let v = eval_expr(access, expr, &[], &[], session)?;
            session.user_vars.insert(name.clone(), v);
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
                access.set_global_isolation(lvl)?;
            } else {
                session.isolation = lvl;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetSystemVar { name, value } => {
            let key = name.to_ascii_lowercase();
            let is_default = matches!(value, Expr::Lit(Value::Null));
            let v = if is_default {
                None
            } else {
                Some(eval_expr(access, value, &[], &[], session)?)
            };
            apply_system_var(session, &key, v)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::SetMultiple { items } => {
            for (name, expr) in items {
                if name.starts_with('@') && !name.starts_with("@@") {
                    let v = eval_expr(access, expr, &[], &[], session)?;
                    session.user_vars.insert(name.trim_start_matches('@').to_string(), v);
                    continue;
                }
                let mut key = name.trim_start_matches('@').to_ascii_lowercase();
                for prefix in ["session.", "global.", "local."] {
                    if let Some(rest) = key.strip_prefix(prefix) {
                        key = rest.to_string();
                        break;
                    }
                }
                let is_default = matches!(expr, Expr::Lit(Value::Null));
                let v = if is_default {
                    None
                } else {
                    Some(eval_expr(access, expr, &[], &[], session)?)
                };
                apply_system_var(session, &key, v)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetNames { charset, collation: _ } => {
            for key in [
                "character_set_client",
                "character_set_connection",
                "character_set_results",
            ] {
                session
                    .system_vars
                    .insert(key.to_string(), Value::Str(charset.clone()));
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetCharacterSet { charset } => {
            for key in ["character_set_client", "character_set_results"] {
                session
                    .system_vars
                    .insert(key.to_string(), Value::Str(charset.clone()));
            }
            session
                .system_vars
                .insert("character_set_connection".to_string(), Value::Str("utf8mb4".to_string()));
            Ok(Outcome::ok_empty())
        }
        Stmt::SetTransaction { global, level, read_only } => {
            if let Some(l) = level {
                let lvl = IsolationLevel::from_mysql(l).ok_or_else(|| {
                    MysqlError::new(1231, "42000", format!("Variable 'transaction_isolation' can't be set to the value of '{}'", l))
                })?;
                if *global {
                    access.set_global_isolation(lvl)?;
                    session.system_vars.insert(
                        "global_transaction_isolation".to_string(),
                        Value::Str(lvl.as_mysql().to_string()),
                    );
                } else {
                    session.isolation = lvl;
                }
            }
            if let Some(ro) = read_only {
                let key = if *global {
                    "global_transaction_read_only"
                } else {
                    "transaction_read_only"
                };
                session.system_vars.insert(
                    key.to_string(),
                    Value::Int(if *ro { 1 } else { 0 }),
                );
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetLocal { .. } => Ok(Outcome::ok_empty()),
        Stmt::SetNew { .. }
        | Stmt::Block { .. }
        | Stmt::Declare { .. }
        | Stmt::If { .. }
        | Stmt::While { .. }
        | Stmt::Leave(_)
        | Stmt::Iterate(_)
        | Stmt::Return(_) => Err(MysqlError::new(
            1064,
            "42000",
            "routine statement is only allowed inside a stored routine or trigger",
        )),
        Stmt::Noop { .. }
        | Stmt::Begin
        | Stmt::Commit
        | Stmt::Rollback
        | Stmt::SetAutocommit(_) => Ok(Outcome::ok_empty()),
    }
}
