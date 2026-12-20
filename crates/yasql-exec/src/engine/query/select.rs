use std::sync::Arc;
use super::*;

pub(crate) fn exec_select_query(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer: &VirtualMap,
) -> SqlResult<Outcome> {
    if sel.limit_param.is_some() || sel.offset_param.is_some() {
        return Err(MysqlError::new(
            1210,
            "HY000",
            "unbound parameter: prepared statements must be executed with COM_STMT_EXECUTE",
        ));
    }
    let mut virtuals = outer.clone();
    for cte in &sel.ctes {
        let vt = if cte.recursive {
            eval_recursive_cte(access, session, cte, &virtuals)?
        } else {
            let out = exec_select_query(access, session, &cte.query, &virtuals)?;
            outcome_to_virtual(out, &cte.columns)?
        };
        virtuals.insert(cte.name.to_ascii_lowercase(), vt);
    }
    let _virt_guard = if virtuals.is_empty() {
        None
    } else {
        Some(push_virtuals(&virtuals))
    };
    if sel.set_ops.is_empty() {
        return exec_select_single(access, session, sel, &virtuals);
    }
    let left_out = if let Some(lb) = &sel.left_branch {
        exec_select_query(access, session, lb, &virtuals)?
    } else {
        let mut core = sel.clone();
        core.ctes.clear();
        core.set_ops.clear();
        core.left_branch = None;
        core.order.clear();
        core.limit = None;
        core.offset = 0;
        core.limit_param = None;
        core.offset_param = None;
        exec_select_single(access, session, &core, &virtuals)?
    };
    let Outcome::Rows {
        columns: left_cols,
        rows: left_rows,
    } = left_out
    else {
        return Err(MysqlError::new(
            1105,
            "HY000",
            "query did not return a result set",
        ));
    };
    let ncols = left_cols.len();
    let mut branch_cols: Vec<Vec<Column>> = vec![left_cols.clone()];
    let mut branch_rows: Vec<Vec<Vec<Value>>> = vec![left_rows];
    for branch in &sel.set_ops {
        let right = exec_select_query(access, session, &branch.stmt, &virtuals)?;
        let Outcome::Rows {
            columns: rcols,
            rows: rrows,
        } = right
        else {
            return Err(MysqlError::new(
                1105,
                "HY000",
                "query did not return a result set",
            ));
        };
        if rcols.len() != ncols {
            return Err(MysqlError::new(
                1222,
                "21000",
                "The used SELECT statements have a different number of columns",
            ));
        }
        branch_cols.push(rcols);
        branch_rows.push(rrows);
    }
    let out_cols = unify_set_rows(&branch_cols, &mut branch_rows, ncols);
    let mut iter = branch_rows.into_iter();
    let mut rows = iter.next().unwrap_or_default();
    for (i, branch) in sel.set_ops.iter().enumerate() {
        let rrows = iter.next().unwrap_or_default();
        rows = combine_set(rows, rrows, branch.op, branch.all);
        let _ = i;
    }
    if !sel.order.is_empty() {
        sort_output_rows(&mut rows, &out_cols, &sel.order)?;
    }
    apply_limit_offset(
        &mut rows,
        sel.offset as usize,
        sel.limit.map(|v| v as usize),
    );
    Ok(Outcome::Rows {
        columns: out_cols,
        rows,
    })
}

pub(crate) fn assign_select_into_target(
    session: &mut Session,
    target: &str,
    value: Value,
    locals: Option<&mut HashMap<String, Value>>,
    types: Option<&HashMap<String, DataType>>,
) -> SqlResult<()> {
    if let Some(user) = target.strip_prefix('@') {
        session
            .user_vars
            .insert(user.trim_start_matches('@').to_ascii_lowercase(), value);
        return Ok(());
    }
    let key = target.to_ascii_lowercase();
    let Some(locals) = locals else {
        return Err(MysqlError::new(
            1327,
            "HY000",
            format!("Undefined variable: '{}'", target),
        ));
    };
    if !locals.contains_key(&key) {
        return Err(MysqlError::new(
            1327,
            "HY000",
            format!("Undefined variable: '{}'", target),
        ));
    }
    let v = if let Some(ty) = types.and_then(|t| t.get(&key)) {
        coerce_value(value, &Column::new(&key, *ty))?
    } else {
        value
    };
    locals.insert(key, v);
    Ok(())
}

pub(crate) fn exec_select_into_values(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    mut locals: Option<&mut HashMap<String, Value>>,
    types: Option<&HashMap<String, DataType>>,
) -> SqlResult<()> {
    let targets = sel.into.as_ref().ok_or_else(|| {
        MysqlError::new(1064, "42000", "INTO clause expected")
    })?;
    let empty: VirtualMap = HashMap::new();
    let resolved = resolve_select(access, session, sel, &empty)?;
    let out = exec_select_query(access, session, &resolved, &empty)?;
    let Outcome::Rows { columns, rows } = out else {
        return Err(MysqlError::new(
            1105,
            "HY000",
            "SELECT INTO did not return rows",
        ));
    };
    if columns.len() != targets.len() {
        return Err(MysqlError::new(
            1222,
            "21000",
            "The used SELECT statements have a different number of columns",
        ));
    }
    if rows.len() > 1 {
        return Err(MysqlError::new(
            1172,
            "42000",
            "Result consisted of more than one row",
        ));
    }
    if let Some(row) = rows.into_iter().next() {
        for (t, v) in targets.iter().zip(row) {
            assign_select_into_target(session, t, v, locals.as_deref_mut(), types)?;
        }
    }
    Ok(())
}

/// Fast path for the common autocommit single-table projection:
/// `SELECT col, ... FROM t WHERE k = literal [ORDER BY pk DESC] [LIMIT n]`.
/// Returns `Ok(None)` for any shape it does not fully cover so the normal
/// resolver/planner/executor handles it with full semantics.
pub(crate) fn try_fast_select(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
) -> SqlResult<Option<Outcome>> {
    if access.is_transactional()
        || access.locks_active()
        || access.has_views()
        || session.isolation == IsolationLevel::Serializable
        || yasql_storage_api::dirty_view_conn().is_some()
    {
        return Ok(None);
    }
    if !sel.ctes.is_empty()
        || !sel.set_ops.is_empty()
        || sel.left_branch.is_some()
        || sel.derived.is_some()
        || sel.values.is_some()
        || !sel.joins.is_empty()
        || sel.table.is_none()
        || sel.table_alias.is_some()
        || !sel.table_alias_cols.is_empty()
        || sel.distinct
        || !sel.group_by.is_empty()
        || sel.having.is_some()
        || sel.lock.is_some()
        || sel.into.is_some()
        || sel.limit_param.is_some()
        || sel.offset_param.is_some()
        || sel.offset != 0
    {
        return Ok(None);
    }
    let table_name = sel.table.as_deref().unwrap();
    if split_table(table_name).0.is_some() {
        return Ok(None);
    }
    // Projection: only plain column references.
    let mut select_cols: Vec<(String, usize)> = Vec::with_capacity(sel.items.len());
    // Filter: single equality between a column and a non-NULL literal.
    let Some(filter) = sel.filter.as_ref() else {
        return Ok(None);
    };
    let (filter_name, filter_val) = match filter {
        Expr::Bin(l, BinOp::Eq, r) => match (&**l, &**r) {
            (Expr::Col(c), Expr::Lit(v)) => (c.as_str(), v),
            (Expr::Lit(v), Expr::Col(c)) => (c.as_str(), v),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    if filter_val.is_null() {
        return Ok(None);
    }
    let Some(schema_arc) = access.schema_arc(table_name) else {
        return Ok(None);
    };
    let schema: &TableSchema = &schema_arc;
    let Some(filter_col) = find_column(&schema.columns, filter_name)
        .or_else(|| find_column(&schema.columns, split_table(filter_name).1))
    else {
        return Ok(None);
    };
    let filter_value = match coerce_value(filter_val.clone(), &schema.columns[filter_col]) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    for item in &sel.items {
        let SelectItem::Col(name) = item else {
            return Ok(None);
        };
        let idx = match find_column(&schema.columns, name)
            .or_else(|| find_column(&schema.columns, split_table(name).1))
        {
            Some(i) => i,
            None => return Ok(None),
        };
        select_cols.push((name.clone(), idx));
    }
    if select_cols.is_empty() {
        return Ok(None);
    }
    let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
    let is_unique_single = (pk_count == 1 && schema.columns[filter_col].primary_key)
        || schema.column_is_unique(filter_col);
    let rows: Vec<StoredRow> = if sel.order.is_empty() {
        if sel.limit.is_some() || !is_unique_single {
            return Ok(None);
        }
        access
            .lookup_unique_row(table_name, &[filter_col], &[filter_value])?
            .into_iter()
            .collect()
    } else {
        let Some(limit) = sel.limit else {
            return Ok(None);
        };
        if sel.order.len() != 1 || pk_count != 1 {
            return Ok(None);
        }
        let (order_name, asc) = &sel.order[0];
        if order_name.starts_with("__expr:") || order_name.parse::<usize>().is_ok() {
            return Ok(None);
        }
        let Some(order_col) = find_column(&schema.columns, order_name)
            .or_else(|| find_column(&schema.columns, split_table(order_name).1))
        else {
            return Ok(None);
        };
        if !schema.columns[order_col].primary_key {
            return Ok(None);
        }
        match access.index_eq_topk_by_col(
            table_name,
            &[filter_col],
            &[filter_value],
            order_col,
            !*asc,
            limit as usize,
        )? {
            Some(r) => r,
            None => return Ok(None),
        }
    };
    let qualifier: Arc<str> = table_name.to_string().into();
    let full_qual: Arc<str> = qualify_table_name(session, table_name).into();
    let mut out_cols: Vec<Column> = Vec::with_capacity(select_cols.len());
    for (name, idx) in &select_cols {
        let mut c = schema.columns[*idx].clone();
        c.qualifier = qualifier.clone();
        c.qualifier_full = full_qual.clone();
        c.name = name.rsplit('.').next().unwrap_or(name).to_string().into();
        out_cols.push(c);
    }
    let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    if select_cols.len() == 1 {
        let idx = select_cols[0].1;
        for mut row in rows {
            let v = row
                .values
                .get_mut(idx)
                .map(|slot| std::mem::replace(slot, Value::Null))
                .unwrap_or(Value::Null);
            out_rows.push(vec![v]);
        }
    } else {
        for row in rows {
            let mut values = Vec::with_capacity(select_cols.len());
            for (_, idx) in &select_cols {
                values.push(row.values.get(*idx).cloned().unwrap_or(Value::Null));
            }
            out_rows.push(values);
        }
    }
    Ok(Some(Outcome::Rows { columns: out_cols, rows: out_rows }))
}

pub(crate) fn exec_select(access: &mut dyn TableAccess, session: &mut Session, sel: &SelectStmt) -> SqlResult<Outcome> {
    if sel.into.is_some() {
        exec_select_into_values(access, session, sel, None, None)?;
        return Ok(Outcome::ok_empty());
    }
    if let Some(out) = try_fast_select(access, session, sel)? {
        return Ok(out);
    }
    let virtuals: VirtualMap = HashMap::new();
    exec_select_query(access, session, sel, &virtuals)
}

/// Sorting comparison: NULLs first ascending, last descending (MySQL order).
pub(crate) fn cmp_for_sort(a: &Value, b: &Value) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => cmp_values(a, b).unwrap_or(Ordering::Equal),
    }
}

pub(crate) fn cmp_for_sort_coll(a: &Value, b: &Value, collation: Option<&str>) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => {
            if let (Value::Str(x), Value::Str(y), Some(coll)) = (a, b, collation) {
                yasql_core::charset::compare_collation(x, y, coll).unwrap_or_else(|_| cmp_values(a, b).unwrap_or(Ordering::Equal))
            } else {
                cmp_values(a, b).unwrap_or(Ordering::Equal)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn order_key_value(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    out_cols: &[Column],
    out_row: &[Value],
    src_cols: &[Column],
    src_row: &[Value],
    aggs: Option<&HashMap<String, Value>>,
) -> SqlResult<Value> {
    if name.starts_with("__expr:") {
        let mut e = yasql_sql::parser::parse_order_expr_sql(name)?;
        if let Some(map) = aggs {
            e = substitute_aggs(&e, map);
        }
        if let Ok(v) = eval_expr(access, &e, src_cols, src_row, session) {
            return Ok(v);
        }
        return eval_expr(access, &e, out_cols, out_row, session);
    }
    if let Ok(n) = name.parse::<usize>() {
        if n >= 1 && n <= out_row.len() {
            return Ok(out_row[n - 1].clone());
        }
    }
    if let Some(idx) = find_column(out_cols, name) {
        return Ok(out_row[idx].clone());
    }
    if let Some(idx) = find_column(src_cols, name) {
        return Ok(src_row.get(idx).cloned().unwrap_or(Value::Null));
    }
    Err(MysqlError::new(
        1054,
        "42S22",
        format!("Unknown column '{}' in 'order clause'", name),
    ))
}
