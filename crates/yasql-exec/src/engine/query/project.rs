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
            SelectItem::StarOf(q) => {
                if !has_from {
                    return Err(MysqlError::syntax("SELECT * requires a FROM clause"));
                }
                for (i, c) in src_cols.iter().enumerate() {
                    if c.merged_away {
                        continue;
                    }
                    let matched = c.qualifier.eq_ignore_ascii_case(q)
                        || c.qualifier_full.eq_ignore_ascii_case(q)
                        || c.qualifier_full
                            .rsplit('.')
                            .next()
                            .map(|t| t.eq_ignore_ascii_case(q))
                            .unwrap_or(false);
                    if !matched {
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
                let name = alias.clone().unwrap_or_else(|| {
                    if let Expr::Func(fname, args) = expr {
                        if fname.eq_ignore_ascii_case("NAME_CONST") {
                            match args.first() {
                                Some(Expr::Lit(v)) => {
                                    if let Some(text) = v.to_text() {
                                        return text;
                                    }
                                }
                                Some(Expr::Func(n, inner))
                                    if (n.eq_ignore_ascii_case("DATE")
                                        || n.eq_ignore_ascii_case("TIME")
                                        || n.eq_ignore_ascii_case("TIMESTAMP"))
                                        && inner.len() == 1 =>
                                {
                                    if let Some(Expr::Lit(v)) = inner.first() {
                                        if let Some(text) = v.to_text() {
                                            return text;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    expr_text(expr)
                });
                let mut out_col = Column::new(&name, infer_type(expr, src_cols));
                if let Expr::Func(fname, args) = expr {
                    if matches!(fname.as_str(), "__CAST_TIME_FSP" | "__CAST_DATETIME_FSP")
                        || fname.eq_ignore_ascii_case("__CAST_DATETIME_FSP")
                    {
                        if let Some(Expr::Lit(Value::Int(n))) = args.get(1) {
                            let prec = (*n).clamp(0, 6);
                            if fname.eq_ignore_ascii_case("__CAST_TIME_FSP") {
                                out_col.type_name = if prec > 0 {
                                    format!("time({})", prec).into()
                                } else {
                                    "time".into()
                                };
                            } else {
                                out_col.type_name = if prec > 0 {
                                    format!("datetime({})", prec).into()
                                } else {
                                    "datetime".into()
                                };
                            }
                        }
                    }
                }
                out_cols.push(out_col);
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
        Expr::Lit(_) | Expr::Star | Expr::Default => Ok(()),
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
