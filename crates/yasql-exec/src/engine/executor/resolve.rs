use super::*;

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
            order_by,
            limit,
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
                order_by: order_by.clone(),
                limit: *limit,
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

pub(crate) fn select_has_unqualified_column(sel: &SelectStmt) -> bool {
    sel.items.iter().any(|it| match it {
        SelectItem::Col(n) => !n.contains('.'),
        SelectItem::Expr(Expr::Col(n), _) => !n.contains('.'),
        _ => false,
    })
}

pub(crate) fn duplicate_table_error(sel: &SelectStmt, q: &str) -> MysqlError {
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
        joins.push(yasql_sql::ast::JoinClause {
            kind: join.kind,
            natural: join.natural,
            table: join.table.clone(),
            alias: join.alias.clone(),
            on: match &join.on {
                Some(e) => Some(resolve_expr(access, session, e, &virtuals)?),
                None => None,
            },
            using: join.using.clone(),
            derived: match &join.derived {
                Some(d) => Some(Box::new(resolve_select(access, session, d, &virtuals)?)),
                None => None,
            },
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
        calc_found_rows: sel.calc_found_rows,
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
