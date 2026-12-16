use std::sync::Arc;
use super::*;

// -- SELECT -----------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum Proj {
    /// Read column `n` of the source row.
    Source(usize),
    /// Evaluate an expression against the source row.
    Value(Expr),
}

/// Resolve output columns and the projection plan without touching any row.
pub(crate) fn type_of_value(v: &Value) -> Option<DataType> {
    match v {
        Value::Null => None,
        Value::Int(_) => Some(DataType::BigInt),
        Value::Double(_) => Some(DataType::Double),
        Value::Decimal(_, scale) => Some(DataType::Decimal {
            precision: 65,
            scale: *scale,
        }),
        Value::Str(s) => Some(DataType::VarChar(s.chars().count().max(1) as u32)),
        Value::Bytes(_) => Some(DataType::Blob),
    }
}

pub(crate) fn refine_output_types(
    access: &dyn TableAccess,
    session: &Session,
    sel: &SelectStmt,
    out_cols: &mut [Column],
) {
    for (item, col) in sel.items.iter().zip(out_cols.iter_mut()) {
        if let SelectItem::Expr(expr, _) = item {
            match expr {
                Expr::UserVar(name) => {
                    if let Some(v) = session.user_vars.get(&name.to_ascii_lowercase()) {
                        if !matches!(v, Value::Decimal(..)) {
                            if let Some(ty) = type_of_value(v) {
                                col.ty = ty;
                            }
                        }
                    }
                }
                Expr::Func(name, _) if col.ty == DataType::VarChar(255) => {
                    let routine = access.routine(name, "FUNCTION");
                    if let Some(r) = routine {
                        if let Some(rs) = r.returns_sql {
                            if let Ok(ty) = parser::parse_type_sql(&rs) {
                                col.ty = ty;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

pub(crate) fn refine_dynamic_types(dyn_cols: &[bool], out_cols: &mut [Column], rows: &[Vec<Value>]) {
    for (i, is_dyn) in dyn_cols.iter().enumerate() {
        if !*is_dyn || out_cols[i].ty != DataType::VarChar(255) {
            continue;
        }
        for row in rows {
            if let Some(v) = row.get(i) {
                if let Some(ty) = type_of_value(v) {
                    out_cols[i].ty = ty;
                    break;
                }
            }
        }
    }
}

pub(crate) fn plan_projection(
    src_cols: &[Column],
    has_from: bool,
    items: &[SelectItem],
) -> SqlResult<(Vec<Column>, Vec<Proj>, Vec<bool>)> {
    let mut proj = Vec::new();
    let mut out_cols = Vec::new();
    let mut dyn_cols = Vec::new();

    for item in items {
        match item {
            SelectItem::Star => {
                if !has_from {
                    return Err(MysqlError::syntax("SELECT * requires a FROM clause"));
                }
                for (i, c) in src_cols.iter().enumerate() {
                    if c.merged_away {
                        continue;
                    }
                    proj.push(Proj::Source(i));
                    out_cols.push(c.clone());
                    dyn_cols.push(false);
                }
            }
            SelectItem::Col(name) => match resolve_column(src_cols, name) {
                Ok(idx) => {
                    proj.push(Proj::Source(idx));
                    let mut c = src_cols[idx].clone();
                    // `SELECT t.col` exposes the unqualified column name.
                    c.name = (name.rsplit('.').next().unwrap_or(name).to_string()).into();
                    out_cols.push(c);
                    dyn_cols.push(false);
                }
                Err(e) if e.code == 1054 || e.code == 1146 => {
                    if let Some(def) = find_outer_column_def(name)? {
                        let colname = name.rsplit('.').next().unwrap_or(name).to_string();
                        let mut c = Column::new(&colname, def.ty);
                        c.nullable = def.nullable;
                        out_cols.push(c);
                        dyn_cols.push(false);
                        proj.push(Proj::Value(Expr::Col(name.clone())));
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            },
            SelectItem::Expr(expr, alias) => {
                validate_expr(expr, src_cols)?;
                let name = alias.clone().unwrap_or_else(|| expr_text(expr));
                out_cols.push(Column::new(&name, infer_type(expr, src_cols)));
                let is_dyn = matches!(
                    expr,
                    Expr::Subquery(_) | Expr::InSubquery { .. }
                ) || matches!(expr, Expr::Func(n, _) if n.eq_ignore_ascii_case("EXISTS"));
                dyn_cols.push(is_dyn);
                proj.push(Proj::Value(expr.clone()));
            }
        }
    }
    Ok((out_cols, proj, dyn_cols))
}

/// Reject unknown column references before any row is evaluated, so that a
/// bad column errors even on an empty table.
pub(crate) fn validate_expr(e: &Expr, cols: &[Column]) -> SqlResult<()> {
    match e {
        Expr::Lit(_) | Expr::Star => Ok(()),
        Expr::Row(items) => {
            for it in items {
                validate_expr(it, cols)?;
            }
            Ok(())
        }
        Expr::Col(name) => match resolve_column(cols, name) {
            Ok(_) => Ok(()),
            Err(e) if e.code == 1054 || e.code == 1146 => {
                if find_outer_column_def(name)?.is_some() {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        },
        Expr::Bin(l, op, r) => {
            validate_expr(l, cols)?;
            validate_expr(r, cols)?;
            if matches!(
                op,
                BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
            ) && (matches!(&**l, Expr::Lit(Value::Str(_))) || matches!(&**r, Expr::Lit(Value::Str(_))))
            {
                let check = |ty_side: &Expr, lit_side: &Expr| -> SqlResult<()> {
                    if let Expr::Lit(Value::Str(s)) = lit_side {
                        if let Expr::Col(_) = ty_side {
                            let ty = infer_type(ty_side, cols);
                            if matches!(ty, DataType::Date | DataType::DateTime | DataType::Time)
                                && parse_datetime(s).is_none()
                            {
                                return Err(MysqlError::new(
                                    1292,
                                    "22007",
                                    format!("Incorrect datetime value: '{}'", s),
                                ));
                            }
                        }
                    }
                    Ok(())
                };
                check(l, r)?;
                check(r, l)?;
            }
            Ok(())
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) => validate_expr(x, cols),
        Expr::Like(a, b, _) => {
            validate_expr(a, cols)?;
            validate_expr(b, cols)
        }
        Expr::In(a, list, _) => {
            validate_expr(a, cols)?;
            for item in list {
                validate_expr(item, cols)?;
            }
            Ok(())
        }
        Expr::Between(a, b, c, _) => {
            validate_expr(a, cols)?;
            validate_expr(b, cols)?;
            validate_expr(c, cols)
        }
        Expr::Func(_, args) => {
            for a in args {
                validate_expr(a, cols)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            if let Some(o) = operand {
                validate_expr(o, cols)?;
            }
            for (cond, value) in whens {
                validate_expr(cond, cols)?;
                validate_expr(value, cols)?;
            }
            if let Some(d) = default {
                validate_expr(d, cols)?;
            }
            Ok(())
        }
        Expr::Cast(inner, _) => validate_expr(inner, cols),
        Expr::Window {
            func,
            partition_by,
            order_by,
            ..
        } => {
            validate_expr(func, cols)?;
            for e in partition_by {
                validate_expr(e, cols)?;
            }
            for (e, _) in order_by {
                validate_expr(e, cols)?;
            }
            Ok(())
        }
        // subqueries are resolved before validation of the outer statement
        Expr::Subquery(_) | Expr::Param(_) | Expr::UserVar(_) => Ok(()),
        Expr::InSubquery { lhs, .. } => validate_expr(lhs, cols),
    }
}


/// Compiled row filter used on the storage scan path: resolves column names
/// once and evaluates simple comparisons/boolean combinations without
/// allocating. Anything else falls back to the generic evaluator.
pub(crate) enum FastVal<'a> {
    Col(usize),
    Lit(&'a Value),
}

pub(crate) enum FastPred<'a> {
    Col(usize),
    Const(bool),
    IsNull(FastVal<'a>, bool),
    Not(Box<FastPred<'a>>),
    Cmp(FastVal<'a>, &'a BinOp, FastVal<'a>),
    And(Box<FastPred<'a>>, Box<FastPred<'a>>),
    Or(Box<FastPred<'a>>, Box<FastPred<'a>>),
    Slow,
}

pub(crate) fn fast_pred_supported(e: &Expr, cols: &[Column]) -> bool {
    match e {
        Expr::Col(name) => resolve_column(cols, name).is_ok(),
        Expr::Lit(_) => true,
        Expr::Bin(l, op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), r) => {
            let _ = op;
            compile_fast_val(l, cols).is_some()
                && compile_fast_val(r, cols).is_some()
                && !fast_val_temporal(l, cols)
                && !fast_val_temporal(r, cols)
        }
        Expr::Bin(l, BinOp::And, r) | Expr::Bin(l, BinOp::Or, r) => {
            fast_pred_supported(l, cols) && fast_pred_supported(r, cols)
        }
        Expr::Not(x) => fast_pred_supported(x, cols),
        Expr::IsNull(x, _) => compile_fast_val(x, cols).is_some(),
        Expr::Window { .. } => false,
        _ => false,
    }
}

fn fast_val_temporal(e: &Expr, cols: &[Column]) -> bool {
    if let Expr::Col(name) = e {
        if let Ok(idx) = resolve_column(cols, name) {
            return matches!(cols[idx].ty, DataType::Date | DataType::DateTime | DataType::Time);
        }
    }
    false
}

pub(crate) fn compile_fast_val<'a>(e: &'a Expr, cols: &[Column]) -> Option<FastVal<'a>> {
    match e {
        Expr::Col(name) => resolve_column(cols, name).ok().map(FastVal::Col),
        Expr::Lit(v) => Some(FastVal::Lit(v)),
        _ => None,
    }
}

pub(crate) fn compile_fast_pred<'a>(e: &'a Expr, cols: &[Column]) -> FastPred<'a> {
    match e {
        Expr::Col(name) => match resolve_column(cols, name) {
            Ok(idx) => FastPred::Col(idx),
            Err(_) => FastPred::Slow,
        },
        Expr::Lit(v) => FastPred::Const(v.truthy()),
        Expr::Bin(l, BinOp::And, r) => FastPred::And(
            Box::new(compile_fast_pred(l, cols)),
            Box::new(compile_fast_pred(r, cols)),
        ),
        Expr::Bin(l, BinOp::Or, r) => FastPred::Or(
            Box::new(compile_fast_pred(l, cols)),
            Box::new(compile_fast_pred(r, cols)),
        ),
        Expr::Not(x) => FastPred::Not(Box::new(compile_fast_pred(x, cols))),
        Expr::IsNull(x, neg) => match compile_fast_val(x, cols) {
            Some(v) => FastPred::IsNull(v, *neg),
            None => FastPred::Slow,
        },
        Expr::Bin(l, op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), r) => {
            match (compile_fast_val(l, cols), compile_fast_val(r, cols)) {
                (Some(a), Some(b)) => FastPred::Cmp(a, op, b),
                _ => FastPred::Slow,
            }
        }
        _ => FastPred::Slow,
    }
}

pub(crate) fn fast_val<'a>(v: &FastVal<'a>, row: &'a [Value]) -> Option<&'a Value> {
    match v {
        FastVal::Col(i) => row.get(*i),
        FastVal::Lit(v) => Some(v),
    }
}

impl FastPred<'_> {
    pub(crate) fn eval(&self, row: &[Value]) -> SqlResult<bool> {
        Ok(self.eval_opt(row)?.unwrap_or_default())
    }

    pub(crate) fn eval_opt(&self, row: &[Value]) -> SqlResult<Option<bool>> {
        match self {
            FastPred::Col(i) => Ok(Some(row.get(*i).map(|v| v.truthy()).unwrap_or(false))),
            FastPred::Const(b) => Ok(Some(*b)),
            FastPred::IsNull(v, neg) => {
                let is_null = match v {
                    FastVal::Col(i) => row.get(*i).map(|x| x.is_null()).unwrap_or(true),
                    FastVal::Lit(x) => x.is_null(),
                };
                Ok(Some(if *neg { !is_null } else { is_null }))
            }
            FastPred::Not(x) => Ok(x.eval_opt(row)?.map(|b| !b)),
            FastPred::Cmp(l, op, r) => {
                let (Some(lv), Some(rv)) = (fast_val(l, row), fast_val(r, row)) else {
                    return Ok(None);
                };
                if lv.is_null() || rv.is_null() {
                    return Ok(None);
                }
                match crate::types::cmp_values(lv, rv) {
                    Some(o) => {
                        let hit = match op {
                            BinOp::Eq => o == Ordering::Equal,
                            BinOp::Ne => o != Ordering::Equal,
                            BinOp::Lt => o == Ordering::Less,
                            BinOp::Le => o != Ordering::Greater,
                            BinOp::Gt => o == Ordering::Greater,
                            BinOp::Ge => o != Ordering::Less,
                            _ => false,
                        };
                        Ok(Some(hit))
                    }
                    None => Ok(None),
                }
            }
            FastPred::And(l, r) => {
                let lv = l.eval_opt(row)?;
                if lv == Some(false) {
                    return Ok(Some(false));
                }
                let rv = r.eval_opt(row)?;
                if rv == Some(false) {
                    return Ok(Some(false));
                }
                Ok(match (lv, rv) {
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                })
            }
            FastPred::Or(l, r) => {
                let lv = l.eval_opt(row)?;
                if lv == Some(true) {
                    return Ok(Some(true));
                }
                let rv = r.eval_opt(row)?;
                if rv == Some(true) {
                    return Ok(Some(true));
                }
                Ok(match (lv, rv) {
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                })
            }
            FastPred::Slow => Err(MysqlError::new(
                1105,
                "HY000",
                "internal error: unsupported predicate in pushdown scan",
            )),
        }
    }
}

#[derive(Clone)]
pub(crate) struct VirtualTable {
    pub(crate) columns: Vec<Column>,
    pub(crate) rows: Vec<StoredRow>,
}

pub(crate) type VirtualMap = HashMap<String, VirtualTable>;

pub(crate) fn lookup_virtual<'a>(virtuals: &'a VirtualMap, name: &str) -> Option<&'a VirtualTable> {
    if virtuals.is_empty() {
        return None;
    }
    let logical = split_table(name).1.to_ascii_lowercase();
    virtuals
        .get(&logical)
        .or_else(|| virtuals.get(&name.to_ascii_lowercase()))
}

pub(crate) fn outcome_to_virtual(out: Outcome, aliases: &[String]) -> SqlResult<VirtualTable> {
    match out {
        Outcome::Rows { mut columns, rows } => {
            if !aliases.is_empty() && aliases.len() != columns.len() {
                return Err(MysqlError::new(
                    1353,
                    "HY000",
                    "In definition of view, derived table or common table expression, SELECT list and column names list have different column counts",
                ));
            }
            for (i, c) in columns.iter_mut().enumerate() {
                c.qualifier = "".into();
                if let Some(name) = aliases.get(i) {
                    c.name = (name.clone()).into();
                }
            }
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, values)| StoredRow::new(i as u64 + 1, values))
                .collect();
            Ok(VirtualTable { columns, rows })
        }
        _ => Err(MysqlError::new(
            1105,
            "HY000",
            "query did not return a result set",
        )),
    }
}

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
            c.ty = ty;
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
    let mut specs: Vec<(usize, bool)> = Vec::with_capacity(order.len());
    for (name, asc) in order {
        if let Some(expr_sql) = name.strip_prefix("__expr:") {
            let e = crate::sql::parser::parse_expr_sql(expr_sql)?;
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
        specs.push((idx, *asc));
    }
    rows.sort_by(|a, b| {
        for (idx, asc) in &specs {
            let av = a.get(*idx).unwrap_or(&Value::Null);
            let bv = b.get(*idx).unwrap_or(&Value::Null);
            let ord = cmp_for_sort(av, bv);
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

pub(crate) fn expr_contains_window(e: &Expr) -> bool {
    match e {
        Expr::Window { .. } => true,
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Subquery(_) => false,
        Expr::Row(items) => items.iter().any(expr_contains_window),
        Expr::Bin(l, _, r) => expr_contains_window(l) || expr_contains_window(r),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            expr_contains_window(x)
        }
        Expr::Like(a, b, _) => expr_contains_window(a) || expr_contains_window(b),
        Expr::In(a, list, _) => expr_contains_window(a) || list.iter().any(expr_contains_window),
        Expr::Between(a, b, c, _) => {
            expr_contains_window(a) || expr_contains_window(b) || expr_contains_window(c)
        }
        Expr::Func(_, args) => args.iter().any(expr_contains_window),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            operand
                .as_ref()
                .map(|x| expr_contains_window(x))
                .unwrap_or(false)
                || whens
                    .iter()
                    .any(|(c, v)| expr_contains_window(c) || expr_contains_window(v))
                || default
                    .as_ref()
                    .map(|x| expr_contains_window(x))
                    .unwrap_or(false)
        }
        Expr::InSubquery { lhs, .. } => expr_contains_window(lhs),
    }
}

pub(crate) fn collect_windows(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Window { .. } => {
            let key = expr_text(e);
            if !out.iter().any(|x| expr_text(x) == key) {
                out.push(e.clone());
            }
        }
        Expr::Bin(l, _, r) => {
            collect_windows(l, out);
            collect_windows(r, out);
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            collect_windows(x, out)
        }
        Expr::Like(a, b, _) => {
            collect_windows(a, out);
            collect_windows(b, out);
        }
        Expr::In(a, list, _) => {
            collect_windows(a, out);
            for x in list {
                collect_windows(x, out);
            }
        }
        Expr::Between(a, b, c, _) => {
            collect_windows(a, out);
            collect_windows(b, out);
            collect_windows(c, out);
        }
        Expr::Func(_, args) => {
            for a in args {
                collect_windows(a, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            if let Some(o) = operand {
                collect_windows(o, out);
            }
            for (c, v) in whens {
                collect_windows(c, out);
                collect_windows(v, out);
            }
            if let Some(d) = default {
                collect_windows(d, out);
            }
        }
        Expr::InSubquery { lhs, .. } => collect_windows(lhs, out),
        Expr::Row(items) => {
            for it in items {
                collect_windows(it, out);
            }
        }
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Subquery(_) => {}
    }
}

pub(crate) fn select_windows(sel: &SelectStmt) -> Vec<Expr> {
    let mut out = Vec::new();
    for item in &sel.items {
        if let SelectItem::Expr(e, _) = item {
            collect_windows(e, &mut out);
        }
    }
    out
}

pub(crate) fn substitute_windows(e: &Expr, map: &HashMap<String, Value>) -> Expr {
    match e {
        Expr::Window { .. } => match map.get(&expr_text(e)) {
            Some(v) => Expr::Lit(v.clone()),
            None => e.clone(),
        },
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(substitute_windows(l, map)),
            *op,
            Box::new(substitute_windows(r, map)),
        ),
        Expr::Not(x) => Expr::Not(Box::new(substitute_windows(x, map))),
        Expr::Neg(x) => Expr::Neg(Box::new(substitute_windows(x, map))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(substitute_windows(x, map)), *n),
        Expr::Like(a, b, n) => Expr::Like(
            Box::new(substitute_windows(a, map)),
            Box::new(substitute_windows(b, map)),
            *n,
        ),
        Expr::In(a, list, n) => Expr::In(
            Box::new(substitute_windows(a, map)),
            list.iter().map(|x| substitute_windows(x, map)).collect(),
            *n,
        ),
        Expr::Between(a, b, c, n) => Expr::Between(
            Box::new(substitute_windows(a, map)),
            Box::new(substitute_windows(b, map)),
            Box::new(substitute_windows(c, map)),
            *n,
        ),
        Expr::Func(name, args) => Expr::Func(
            name.clone(),
            args.iter().map(|a| substitute_windows(a, map)).collect(),
        ),
        Expr::Case {
            operand,
            whens,
            default,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(substitute_windows(o, map))),
            whens: whens
                .iter()
                .map(|(c, v)| (substitute_windows(c, map), substitute_windows(v, map)))
                .collect(),
            default: default
                .as_ref()
                .map(|d| Box::new(substitute_windows(d, map))),
        },
        Expr::Cast(x, ty) => Expr::Cast(Box::new(substitute_windows(x, map)), *ty),
        Expr::InSubquery { lhs, sub, negated } => Expr::InSubquery {
            lhs: Box::new(substitute_windows(lhs, map)),
            sub: sub.clone(),
            negated: *negated,
        },
        other => other.clone(),
    }
}

pub(crate) fn eval_with_windows(
    access: &mut dyn TableAccess,
    e: &Expr,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
    wins: Option<&HashMap<String, Value>>,
) -> SqlResult<Value> {
    if let Some(map) = wins {
        if expr_contains_window(e) {
            let rewritten = substitute_windows(e, map);
            return eval_expr(access, &rewritten, cols, row, session);
        }
    }
    eval_expr(access, e, cols, row, session)
}

pub(crate) fn window_frame_bounds(
    frame: Option<&WindowFrame>,
    order_by: &[(Expr, bool)],
    okv: &[(usize, Vec<Value>)],
    pos: usize,
    peer_start: &[usize],
    peer_end: &[usize],
) -> (isize, isize) {
    use FrameBound::*;
    let len = okv.len();
    if len == 0 {
        return (0, -1);
    }
    let effective: WindowFrame = match frame {
        Some(f) => f.clone(),
        None => {
            if order_by.is_empty() {
                WindowFrame {
                    units: WindowUnits::Range,
                    start: UnboundedPreceding,
                    end: UnboundedFollowing,
                }
            } else {
                WindowFrame {
                    units: WindowUnits::Range,
                    start: UnboundedPreceding,
                    end: CurrentRow,
                }
            }
        }
    };
    let len_i = len as isize;
    let pos_i = pos as isize;
    let bound_pos = |b: &FrameBound, is_start: bool| -> isize {
        match b {
            UnboundedPreceding => 0,
            UnboundedFollowing => len_i - 1,
            CurrentRow => {
                if effective.units == WindowUnits::Rows {
                    pos_i
                } else if is_start {
                    peer_start[pos] as isize
                } else {
                    peer_end[pos] as isize
                }
            }
            Preceding(_) | Following(_) => {
                if effective.units == WindowUnits::Rows {
                    let off = match b {
                        Preceding(n) => -(*n as isize),
                        Following(n) => *n as isize,
                        _ => 0,
                    };
                    pos_i + off
                } else if order_by.len() != 1 || okv[pos].1.is_empty() {
                    if is_start {
                        peer_start[pos] as isize
                    } else {
                        peer_end[pos] as isize
                    }
                } else if let Some(cur) = okv[pos].1[0].as_f64() {
                    let n = match b {
                        Preceding(n) => *n as f64,
                        Following(n) => *n as f64,
                        _ => 0.0,
                    };
                    let asc = order_by[0].1;
                    let delta = match b {
                        Preceding(_) => -n,
                        Following(_) => n,
                        _ => 0.0,
                    };
                    let target = if asc { cur + delta } else { cur - delta };
                    if is_start {
                        let mut p = 0usize;
                        while p < len {
                            let k = okv[p].1[0].as_f64().unwrap_or(f64::NAN);
                            let ok = if asc { k >= target } else { k <= target };
                            if ok {
                                break;
                            }
                            p += 1;
                        }
                        p as isize
                    } else {
                        let mut p = len as isize - 1;
                        while p >= 0 {
                            let k = okv[p as usize].1[0].as_f64().unwrap_or(f64::NAN);
                            let ok = if asc { k <= target } else { k >= target };
                            if ok {
                                break;
                            }
                            p -= 1;
                        }
                        p
                    }
                } else if is_start {
                    peer_start[pos] as isize
                } else {
                    peer_end[pos] as isize
                }
            }
        }
    };
    let lo_raw = bound_pos(&effective.start, true);
    let hi_raw = bound_pos(&effective.end, false);
    if hi_raw < 0 || lo_raw >= len_i || lo_raw > hi_raw {
        return (0, -1);
    }
    (lo_raw.max(0), hi_raw.min(len_i - 1))
}

pub(crate) fn window_agg_arg<'a>(fname: &str, args: &'a [Expr]) -> SqlResult<(bool, &'a Expr)> {
    match args {
        [Expr::Func(f, inner)] if f == "__DISTINCT" => {
            if let Some(e) = inner.first() {
                Ok((true, e))
            } else {
                Err(MysqlError::new(
                    1305,
                    "42000",
                    format!("{}() expects one argument", fname),
                ))
            }
        }
        [e] => Ok((false, e)),
        [] => Err(MysqlError::new(
            1305,
            "42000",
            format!("{}() expects one argument", fname),
        )),
        _ => Err(MysqlError::new(
            1305,
            "42000",
            format!("{}() expects one argument", fname),
        )),
    }
}

pub(crate) fn compute_windows(
    access: &mut dyn TableAccess,
    windows: &[Expr],
    rows: &[StoredRow],
    cols: &[Column],
    session: &mut Session,
) -> SqlResult<Vec<HashMap<String, Value>>> {
    compute_windows_with(windows, rows.len(), |e, ri| {
        eval_expr(access, e, cols, &rows[ri].values, session)
    })
}

pub(crate) fn compute_windows_with<F>(
    windows: &[Expr],
    nrows: usize,
    mut eval: F,
) -> SqlResult<Vec<HashMap<String, Value>>>
where
    F: FnMut(&Expr, usize) -> SqlResult<Value>,
{
    use std::collections::HashSet;
    let mut maps: Vec<HashMap<String, Value>> =
        (0..nrows).map(|_| HashMap::new()).collect();
    for win_expr in windows {
        let Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } = win_expr
        else {
            continue;
        };
        let key_name = expr_text(win_expr);
        let (fname, fargs) = match &**func {
            Expr::Func(name, args) => (name.to_ascii_uppercase(), args.as_slice()),
            _ => {
                return Err(MysqlError::new(
                    1305,
                    "42000",
                    "window function expected",
                ))
            }
        };
        let mut index: HashMap<Vec<String>, usize> = HashMap::new();
        let mut partitions: Vec<Vec<usize>> = Vec::new();
        for ri in 0..nrows {
            let mut k = Vec::with_capacity(partition_by.len());
            for e in partition_by {
                k.push(dedup_key(&eval(e, ri)?));
            }
            match index.get(&k) {
                Some(pi) => partitions[*pi].push(ri),
                None => {
                    index.insert(k, partitions.len());
                    partitions.push(vec![ri]);
                }
            }
        }
        for part in partitions {
            let mut okv: Vec<(usize, Vec<Value>)> = Vec::with_capacity(part.len());
            for &ri in &part {
                let mut kv = Vec::with_capacity(order_by.len());
                for (e, _) in order_by {
                    kv.push(eval(e, ri)?);
                }
                okv.push((ri, kv));
            }
            if !order_by.is_empty() {
                okv.sort_by(|(_, ka), (_, kb)| {
                    for (k, (_, asc)) in order_by.iter().enumerate() {
                        let o = cmp_for_sort(&ka[k], &kb[k]);
                        if o != Ordering::Equal {
                            return if *asc { o } else { o.reverse() };
                        }
                    }
                    Ordering::Equal
                });
            }
            let len = okv.len();
            let mut rank = vec![0i64; len];
            let mut dense = vec![0i64; len];
            let mut peer_start = vec![0usize; len];
            let mut peer_end = vec![len.saturating_sub(1); len];
            let same_peer = |a: &[Value], b: &[Value]| -> bool {
                if order_by.is_empty() {
                    return true;
                }
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| cmp_for_sort(x, y) == Ordering::Equal)
            };
            if len > 0 {
                let mut i = 0usize;
                let mut d = 0i64;
                while i < len {
                    let mut j = i;
                    while j + 1 < len && same_peer(&okv[i].1, &okv[j + 1].1) {
                        j += 1;
                    }
                    d += 1;
                    for p in i..=j {
                        rank[p] = (i + 1) as i64;
                        dense[p] = d;
                        peer_start[p] = i;
                        peer_end[p] = j;
                    }
                    i = j + 1;
                }
            }
            for pos in 0..len {
                let ri = okv[pos].0;
                let (lo, hi) = window_frame_bounds(
                    frame.as_ref(),
                    order_by,
                    &okv,
                    pos,
                    &peer_start,
                    &peer_end,
                );
                let val = match fname.as_str() {
                    "ROW_NUMBER" => Value::Int((pos + 1) as i64),
                    "RANK" => Value::Int(rank[pos]),
                    "DENSE_RANK" => Value::Int(dense[pos]),
                    "PERCENT_RANK" => {
                        if len <= 1 {
                            Value::Double(0.0)
                        } else {
                            Value::Double((rank[pos] - 1) as f64 / (len - 1) as f64)
                        }
                    }
                    "CUME_DIST" => {
                        if len == 0 {
                            Value::Double(0.0)
                        } else {
                            Value::Double((peer_end[pos] + 1) as f64 / len as f64)
                        }
                    }
                    "NTILE" => {
                        let n = if let Some(e) = fargs.first() {
                            match eval(e, ri)? {
                                Value::Int(i) if i > 0 => i as usize,
                                Value::Double(d) if d > 0.0 && d <= i64::MAX as f64 => d as usize,
                                Value::Decimal(d, s)
                                    if d > 0 && d <= i64::MAX as i128 * 10i128.pow(s as u32) =>
                                {
                                    (d / 10i128.pow(s as u32)) as usize
                                }
                                _ => {
                                    return Err(MysqlError::new(
                                        1210,
                                        "HY000",
                                        "Incorrect arguments to ntile",
                                    ));
                                }
                            }
                        } else {
                            return Err(MysqlError::new(
                                1210,
                                "HY000",
                                "Incorrect arguments to ntile",
                            ));
                        };
                        let base = len / n;
                        let rem = len % n;
                        let mut bucket = 1usize;
                        let mut cur = 0usize;
                        for b in 1..=n {
                            let size = base + if b <= rem { 1 } else { 0 };
                            if pos < cur + size {
                                bucket = b;
                                break;
                            }
                            cur += size;
                        }
                        Value::Int(bucket as i64)
                    }
                    "LEAD" | "LAG" => {
                        let offset = if fargs.len() >= 2 {
                            eval(&fargs[1], ri)?.as_i64().unwrap_or(1).max(0) as isize
                        } else {
                            1
                        };
                        let target = if fname == "LEAD" {
                            pos as isize + offset
                        } else {
                            pos as isize - offset
                        };
                        if target >= 0 && (target as usize) < len {
                            let tr = okv[target as usize].0;
                            eval(&fargs[0], tr)?
                        } else if fargs.len() >= 3 {
                            eval(&fargs[2], ri)?
                        } else {
                            Value::Null
                        }
                    }
                    "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" => {
                        if lo > hi {
                            Value::Null
                        } else {
                            let target_pos: Option<usize> = if fname == "FIRST_VALUE" {
                                Some(lo as usize)
                            } else if fname == "LAST_VALUE" {
                                Some(hi as usize)
                            } else {
                                let n = if fargs.len() >= 2 {
                                    eval(&fargs[1], ri)?.as_i64().unwrap_or(1)
                                } else {
                                    1
                                };
                                if n >= 1 {
                                    let p = lo + (n - 1) as isize;
                                    if p <= hi {
                                        Some(p as usize)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            };
                            match target_pos {
                                Some(p) => {
                                    let tr = okv[p].0;
                                    eval(&fargs[0], tr)?
                                }
                                None => Value::Null,
                            }
                        }
                    }
                    "COUNT" => {
                        if matches!(fargs, [Expr::Star]) {
                            Value::Int(if lo > hi { 0 } else { (hi - lo + 1) as i64 })
                        } else if fargs.is_empty() {
                            return Err(MysqlError::new(
                                1305,
                                "42000",
                                "COUNT() expects one argument",
                            ));
                        } else {
                            let (distinct, e) = window_agg_arg(&fname, fargs)?;
                            let mut seen = HashSet::new();
                            let mut n = 0i64;
                            if lo <= hi {
                                for p in lo..=hi {
                                    let tr = okv[p as usize].0;
                                    let v = eval(e, tr)?;
                                    if !v.is_null()
                                        && (!distinct || seen.insert(dedup_key(&v)))
                                    {
                                        n += 1;
                                    }
                                }
                            }
                            Value::Int(n)
                        }
                    }
                    "BIT_AND" | "BIT_OR" | "BIT_XOR" => {
                        let (_, e) = window_agg_arg(&fname, fargs)?;
                        let mut acc: u64 = if fname == "BIT_AND" { u64::MAX } else { 0 };
                        let mut any = false;
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if v.is_null() {
                                    continue;
                                }
                                any = true;
                                let x = v.as_i64().unwrap_or(0) as u64;
                                match fname.as_str() {
                                    "BIT_AND" => acc &= x,
                                    "BIT_OR" => acc |= x,
                                    _ => acc ^= x,
                                }
                            }
                        }
                        if !any && fname != "BIT_AND" {
                            Value::Int(0)
                        } else {
                            Value::Int(acc as i64)
                        }
                    }
                    "STDDEV" | "STDDEV_POP" | "STDDEV_SAMP" | "VARIANCE" | "VAR_POP"
                    | "VAR_SAMP" => {
                        let (_, e) = window_agg_arg(&fname, fargs)?;
                        let mut vals = Vec::new();
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if let Some(f) = v.as_f64() {
                                    vals.push(f);
                                }
                            }
                        }
                        if vals.is_empty() {
                            Value::Null
                        } else {
                            let n = vals.len() as f64;
                            let mean = vals.iter().sum::<f64>() / n;
                            let sq: f64 = vals.iter().map(|x| (x - mean) * (x - mean)).sum();
                            let sample = matches!(fname.as_str(), "STDDEV_SAMP" | "VAR_SAMP" | "STDDEV");
                            if sample && vals.len() < 2 {
                                Value::Null
                            } else {
                                let var = if sample { sq / (n - 1.0) } else { sq / n };
                                if fname.contains("STDDEV") {
                                    Value::Double(var.sqrt())
                                } else {
                                    Value::Double(var)
                                }
                            }
                        }
                    }
                    "SUM" | "AVG" | "MIN" | "MAX" => {
                        let (distinct, e) = window_agg_arg(&fname, fargs)?;
                        let mut values: Vec<Value> = Vec::new();
                        let mut seen = HashSet::new();
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if v.is_null() {
                                    continue;
                                }
                                if distinct && !seen.insert(dedup_key(&v)) {
                                    continue;
                                }
                                values.push(v);
                            }
                        }
                        if values.is_empty() {
                            Value::Null
                        } else {
                            match fname.as_str() {
                                "MIN" => values
                                    .into_iter()
                                    .reduce(|a, b| {
                                        if cmp_values(&a, &b) == Some(Ordering::Greater) {
                                            b
                                        } else {
                                            a
                                        }
                                    })
                                    .unwrap_or(Value::Null),
                                "MAX" => values
                                    .into_iter()
                                    .reduce(|a, b| {
                                        if cmp_values(&a, &b) == Some(Ordering::Less) {
                                            b
                                        } else {
                                            a
                                        }
                                    })
                                    .unwrap_or(Value::Null),
                                "SUM" => {
                                    if values.iter().all(|v| matches!(v, Value::Int(_))) {
                                        let sum: i64 = values.iter().filter_map(|v| v.as_i64()).sum();
                                        Value::Int(sum)
                                    } else {
                                        let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                                        Value::Double(sum)
                                    }
                                }
                                _ => {
                                    let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                                    Value::Double(sum / values.len() as f64)
                                }
                            }
                        }
                    }
                    other => {
                        return Err(MysqlError::new(
                            1305,
                            "42000",
                            format!("FUNCTION {} does not exist in yasql", other),
                        ))
                    }
                };
                maps[ri].insert(key_name.clone(), val);
            }
        }
    }
    Ok(maps)
}

pub(crate) fn materialize_view(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    virtuals: &VirtualMap,
) -> SqlResult<Option<VirtualTable>> {
    let Some(vd) = access.view(name) else {
        return Ok(None);
    };
    std::thread_local! {
        static VIEW_STACK: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let key = split_table(name).1.to_ascii_lowercase();
    let cycle = VIEW_STACK.with(|st| st.borrow().iter().any(|x| x == &key));
    if cycle {
        return Err(MysqlError::new(
            1462,
            "HY000",
            format!("View '{}' references itself", name),
        ));
    }
    VIEW_STACK.with(|st| st.borrow_mut().push(key));
    let result = (|| -> SqlResult<VirtualTable> {
        let stmt = crate::sql::parser::parse(&vd.query_sql)?;
        let sel = match stmt {
            Stmt::Select(sel) => sel,
            _ => {
                return Err(MysqlError::new(
                    1064,
                    "42000",
                    "view definition must be a SELECT statement",
                ))
            }
        };
        let resolved = resolve_select(access, session, &sel, virtuals)?;
        let out = exec_select_query(access, session, &resolved, virtuals)?;
        outcome_to_virtual(out, &vd.columns)
    })();
    VIEW_STACK.with(|st| {
        st.borrow_mut().pop();
    });
    result.map(Some)
}

thread_local! {
    static ACTIVE_VIRTUALS: std::cell::RefCell<Vec<VirtualMap>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) struct VirtualGuard;
impl Drop for VirtualGuard {
    fn drop(&mut self) {
        ACTIVE_VIRTUALS.with(|st| {
            st.borrow_mut().pop();
        });
    }
}

pub(crate) fn push_virtuals(v: &VirtualMap) -> VirtualGuard {
    ACTIVE_VIRTUALS.with(|st| st.borrow_mut().push(v.clone()));
    VirtualGuard
}

pub(crate) fn current_virtuals() -> VirtualMap {
    ACTIVE_VIRTUALS.with(|st| st.borrow().last().cloned().unwrap_or_default())
}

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
fn try_fast_select(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
) -> SqlResult<Option<Outcome>> {
    if access.is_transactional()
        || access.locks_active()
        || access.has_views()
        || session.isolation == IsolationLevel::Serializable
        || crate::storage::dirty_view_conn().is_some()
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

pub(crate) fn order_key_value(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    out_cols: &[Column],
    out_row: &[Value],
    src_cols: &[Column],
    src_row: &[Value],
) -> SqlResult<Value> {
    if let Some(expr_sql) = name.strip_prefix("__expr:") {
        let e = crate::sql::parser::parse_expr_sql(expr_sql)?;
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
