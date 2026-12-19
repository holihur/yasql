use super::*;

pub(crate) fn row_key(row: &[Value]) -> Vec<String> {
    row.iter().map(dedup_key).collect()
}

/// Determine the common MySQL result type for set-operation branches.
pub(crate) fn set_common_type(columns: &[Column], rows: &[Vec<Value>], idx: usize) -> Option<DataType> {
    let all_null = !rows.is_empty() && rows.iter().all(|r| r.get(idx).is_some_and(|v| v.is_null()));
    if all_null {
        return None;
    }
    columns.get(idx).map(|c| c.ty)
}

pub(crate) fn unify_set_type(branch_cols: &[Vec<Column>], branch_rows: &[Vec<Vec<Value>>], idx: usize) -> DataType {
    let mut types: Vec<DataType> = Vec::new();
    for (cols, rows) in branch_cols.iter().zip(branch_rows.iter()) {
        if let Some(ty) = set_common_type(cols, rows, idx) {
            types.push(ty);
        }
    }
    if types.is_empty() {
        return branch_cols
            .first()
            .and_then(|c| c.get(idx))
            .map(|c| c.ty)
            .unwrap_or(DataType::VarChar(255));
    }
    let mut all_numeric = true;
    let mut has_double = false;
    let mut has_decimal = false;
    let mut max_scale = 0u8;
    let mut has_blob = false;
    let mut all_date = true;
    let mut all_datetime = true;
    let mut all_time = true;
    let mut any_text = false;
    let mut max_varchar = 1u32;
    for ty in &types {
        match ty {
            DataType::Int | DataType::BigInt => {}
            DataType::Decimal { scale, .. } => {
                has_decimal = true;
                max_scale = max_scale.max(*scale);
            }
            DataType::Double => {
                has_double = true;
            }
            _ => {
                all_numeric = false;
                match ty {
                    DataType::Blob => has_blob = true,
                    DataType::Date => {
                        all_datetime = false;
                        all_time = false;
                    }
                    DataType::DateTime => {
                        all_date = false;
                        all_time = false;
                    }
                    DataType::Time => {
                        all_date = false;
                        all_datetime = false;
                    }
                    DataType::Text => {
                        any_text = true;
                        all_date = false;
                        all_datetime = false;
                        all_time = false;
                    }
                    DataType::VarChar(n) => {
                        max_varchar = max_varchar.max(*n);
                        all_date = false;
                        all_datetime = false;
                        all_time = false;
                    }
                    _ => {
                        all_date = false;
                        all_datetime = false;
                        all_time = false;
                    }
                }
            }
        }
    }
    if all_numeric {
        if has_double {
            DataType::Double
        } else if has_decimal {
            DataType::Decimal {
                precision: 65,
                scale: max_scale,
            }
        } else if types.iter().any(|t| matches!(t, DataType::Int)) {
            DataType::Int
        } else {
            DataType::BigInt
        }
    } else if types.iter().all(|t| matches!(t, DataType::Date)) && all_date {
        DataType::Date
    } else if types.iter().all(|t| matches!(t, DataType::DateTime)) && all_datetime {
        DataType::DateTime
    } else if types.iter().all(|t| matches!(t, DataType::Time)) && all_time {
        DataType::Time
    } else if has_blob && !any_text && types.iter().all(|t| matches!(t, DataType::Blob | DataType::Int | DataType::BigInt | DataType::Decimal { .. } | DataType::Double)) {
        DataType::Blob
    } else if any_text {
        DataType::Text
    } else {
        DataType::VarChar(max_varchar.max(1))
    }
}

pub(crate) fn cast_set_value(v: &Value, ty: &DataType) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    match ty {
        DataType::Int | DataType::BigInt => match v {
            Value::Int(i) => Value::Int(*i),
            other => Value::Int(other.as_i64().unwrap_or(0)),
        },
        DataType::Double => Value::Double(v.as_f64().unwrap_or(0.0)),
        DataType::Decimal { scale, .. } => {
            let digits = parse_decimal(v, *scale).unwrap_or(0);
            Value::Decimal(digits, *scale)
        }
        DataType::Blob => Value::Bytes(match v {
            Value::Bytes(b) => b.clone(),
            Value::Str(s) => s.as_bytes().to_vec(),
            other => other.to_text().unwrap_or_default().into_bytes(),
        }),
        _ => Value::Str(v.to_text().unwrap_or_default()),
    }
}

pub(crate) fn unify_set_rows(
    branch_cols: &[Vec<Column>],
    branch_rows: &mut [Vec<Vec<Value>>],
    ncols: usize,
) -> Vec<Column> {
    let mut out_cols = branch_cols
        .first()
        .cloned()
        .unwrap_or_default();
    for j in 0..ncols {
        let ty = unify_set_type(branch_cols, branch_rows, j);
        if let Some(c) = out_cols.get_mut(j) {
            if c.ty != ty {
                c.ty = ty;
                // The set operation recomputes the result type; discard the
                // first branch's declared spelling so wire metadata follows
                // the unified type (e.g. INT UNION VARCHAR -> VARCHAR).
                c.type_name = Arc::from("");
            }
        }
        for rows in branch_rows.iter_mut() {
            for row in rows.iter_mut() {
                if let Some(slot) = row.get_mut(j) {
                    *slot = cast_set_value(slot, &ty);
                }
            }
        }
    }
    out_cols
}

pub(crate) fn combine_set(
    mut left: Vec<Vec<Value>>,
    right: Vec<Vec<Value>>,
    op: SetOpKind,
    all: bool,
) -> Vec<Vec<Value>> {
    use std::collections::{HashMap, HashSet};
    match op {
        SetOpKind::Union => {
            if all {
                left.extend(right);
                return left;
            }
            let mut seen: HashSet<Vec<String>> = HashSet::new();
            let mut out = Vec::new();
            for row in left.into_iter().chain(right) {
                if seen.insert(row_key(&row)) {
                    out.push(row);
                }
            }
            out
        }
        SetOpKind::Intersect => {
            if all {
                let mut counts: HashMap<Vec<String>, usize> = HashMap::new();
                for row in &right {
                    *counts.entry(row_key(row)).or_insert(0) += 1;
                }
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    if let Some(c) = counts.get_mut(&k) {
                        if *c > 0 {
                            *c -= 1;
                            out.push(row);
                        }
                    }
                }
                out
            } else {
                let rset: HashSet<Vec<String>> = right.iter().map(|r| row_key(r)).collect();
                let mut seen: HashSet<Vec<String>> = HashSet::new();
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    if rset.contains(&k) && seen.insert(k) {
                        out.push(row);
                    }
                }
                out
            }
        }
        SetOpKind::Except => {
            if all {
                let mut counts: HashMap<Vec<String>, usize> = HashMap::new();
                for row in &right {
                    *counts.entry(row_key(row)).or_insert(0) += 1;
                }
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    match counts.get_mut(&k) {
                        Some(c) if *c > 0 => *c -= 1,
                        _ => out.push(row),
                    }
                }
                out
            } else {
                let rset: HashSet<Vec<String>> = right.iter().map(|r| row_key(r)).collect();
                let mut seen: HashSet<Vec<String>> = HashSet::new();
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    if !rset.contains(&k) && seen.insert(k) {
                        out.push(row);
                    }
                }
                out
            }
        }
    }
}

pub(crate) fn sort_output_rows(
    rows: &mut [Vec<Value>],
    cols: &[Column],
    order: &[(String, bool)],
) -> SqlResult<()> {
    let mut specs: Vec<(usize, bool, Option<String>)> = Vec::with_capacity(order.len());
    for (name, asc) in order {
        if name.starts_with("__expr:") {
            let e = yasql_sql::parser::parse_order_expr_sql(name)?;
            let mut aggs = Vec::new();
            collect_aggs(&e, &mut aggs);
            if !aggs.is_empty() || expr_contains_window(&e) {
                return Err(MysqlError::new(
                    1221,
                    "HY000",
                    "Incorrect usage of UNION and ORDER BY",
                ));
            }
        }
        let idx = if let Ok(n) = name.parse::<usize>() {
            if n >= 1 && n <= cols.len() {
                n - 1
            } else {
                return Err(MysqlError::new(
                    1054,
                    "42S22",
                    format!("Unknown column '{}' in 'order clause'", name),
                ));
            }
        } else if let Some(idx) = find_column(cols, name) {
            idx
        } else {
            return Err(MysqlError::new(
                1054,
                "42S22",
                format!("Unknown column '{}' in 'order clause'", name),
            ));
        };
        let coll = cols.get(idx).map(|c| c.collation.to_string()).filter(|c| !c.is_empty());
        specs.push((idx, *asc, coll));
    }
    rows.sort_by(|a, b| {
        for (idx, asc, coll) in &specs {
            let av = a.get(*idx).unwrap_or(&Value::Null);
            let bv = b.get(*idx).unwrap_or(&Value::Null);
            let ord = cmp_for_sort_coll(av, bv, coll.as_deref());
            if ord != Ordering::Equal {
                return if *asc { ord } else { ord.reverse() };
            }
        }
        Ordering::Equal
    });
    Ok(())
}

pub(crate) fn apply_limit_offset(rows: &mut Vec<Vec<Value>>, offset: usize, limit: Option<usize>) {
    if offset > 0 {
        if offset >= rows.len() {
            rows.clear();
        } else {
            rows.drain(0..offset);
        }
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
}

pub(crate) fn eval_recursive_cte(
    access: &mut dyn TableAccess,
    session: &mut Session,
    cte: &Cte,
    outer: &VirtualMap,
) -> SqlResult<VirtualTable> {
    if cte.query.set_ops.len() != 1 {
        return Err(MysqlError::new(
            1235,
            "42000",
            "recursive CTE must have the form anchor UNION [ALL] recursive term",
        ));
    }
    let branch = &cte.query.set_ops[0];
    let distinct = !branch.all;
    let mut anchor_sel = cte.query.clone();
    anchor_sel.ctes.clear();
    anchor_sel.set_ops.clear();
    anchor_sel.order.clear();
    anchor_sel.limit = None;
    anchor_sel.offset = 0;
    let anchor_out = exec_select_single(access, session, &anchor_sel, outer)?;
    let anchor_vt = outcome_to_virtual(anchor_out, &cte.columns)?;
    let cols = anchor_vt.columns;
    let mut all_rows: Vec<Vec<Value>> = anchor_vt.rows.into_iter().map(|r| r.values).collect();
    let mut seen: std::collections::HashSet<Vec<String>> = std::collections::HashSet::new();
    if distinct {
        for r in &all_rows {
            seen.insert(row_key(r));
        }
    }
    let mut working: Vec<Vec<Value>> = all_rows.clone();
    let mut iterations = 0usize;
    while !working.is_empty() {
        iterations += 1;
        if iterations > 1000 {
            return Err(MysqlError::new(
                3636,
                "HY000",
                "Recursive query aborted after 1001 iterations. Try increasing @@cte_max_recursion_depth to a larger value.",
            ));
        }
        let mut ctx = outer.clone();
        let vt = VirtualTable {
            columns: cols.clone(),
            rows: working
                .iter()
                .enumerate()
                .map(|(i, r)| StoredRow::new(i as u64 + 1, r.clone()))
                .collect(),
        };
        ctx.insert(cte.name.to_ascii_lowercase(), vt);
        let step_out = exec_select_query(access, session, &branch.stmt, &ctx)?;
        let Outcome::Rows {
            columns: step_cols,
            rows: step_rows,
        } = step_out
        else {
            return Err(MysqlError::new(
                1105,
                "HY000",
                "query did not return a result set",
            ));
        };
        if step_cols.len() != cols.len() {
            return Err(MysqlError::new(
                1222,
                "21000",
                "The used SELECT statements have a different number of columns",
            ));
        }
        let mut next_working: Vec<Vec<Value>> = Vec::new();
        for row in step_rows {
            if distinct {
                if seen.insert(row_key(&row)) {
                    next_working.push(row);
                }
            } else {
                next_working.push(row);
            }
        }
        if next_working.is_empty() {
            break;
        }
        if all_rows.len() + next_working.len() > 100_000 {
            return Err(MysqlError::new(
                3636,
                "HY000",
                "Recursive query aborted: result too large",
            ));
        }
        all_rows.extend(next_working.iter().cloned());
        working = next_working;
    }
    if !cte.query.order.is_empty() {
        sort_output_rows(&mut all_rows, &cols, &cte.query.order)?;
    }
    apply_limit_offset(
        &mut all_rows,
        cte.query.offset as usize,
        cte.query.limit.map(|v| v as usize),
    );
    let rows = all_rows
        .into_iter()
        .enumerate()
        .map(|(i, v)| StoredRow::new(i as u64 + 1, v))
        .collect();
    Ok(VirtualTable { columns: cols, rows })
}
