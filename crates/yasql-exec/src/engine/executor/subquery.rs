use super::*;

pub(crate) fn expr_has_subquery(e: &Expr) -> bool {
    match e {
        Expr::Subquery(_) | Expr::InSubquery { .. } => true,
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Default => false,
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
