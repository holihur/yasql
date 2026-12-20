use super::*;

pub(crate) fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT" | "SUM" | "AVG" | "MIN" | "MAX" | "FIRST" | "LAST"
            | "STD" | "STDDEV" | "STDDEV_POP" | "STDDEV_SAMP" | "VARIANCE" | "VAR_POP"
            | "VAR_SAMP" | "BIT_AND" | "BIT_OR" | "BIT_XOR" | "GROUP_CONCAT"
    )
}

pub(crate) fn collect_aggs(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Func(name, args) => {
            if is_aggregate_name(name) {
                if !out.iter().any(|x| expr_text(x) == expr_text(e)) {
                    out.push(e.clone());
                }
                return;
            }
            for a in args {
                collect_aggs(a, out);
            }
        }
        Expr::Bin(l, _, r) => {
            collect_aggs(l, out);
            collect_aggs(r, out);
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) => collect_aggs(x, out),
        Expr::Like(a, b, _) => {
            collect_aggs(a, out);
            collect_aggs(b, out);
        }
        Expr::In(a, list, _) => {
            collect_aggs(a, out);
            for i in list {
                collect_aggs(i, out);
            }
        }
        Expr::Between(a, b, c, _) => {
            collect_aggs(a, out);
            collect_aggs(b, out);
            collect_aggs(c, out);
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            if let Some(o) = operand {
                collect_aggs(o, out);
            }
            for (c, v) in whens {
                collect_aggs(c, out);
                collect_aggs(v, out);
            }
            if let Some(d) = default {
                collect_aggs(d, out);
            }
        }
        Expr::Cast(x, _) => collect_aggs(x, out),
        Expr::InSubquery { lhs, .. } => collect_aggs(lhs, out),
        // Window functions are computed per row over the grouped/post-filter
        // rowset; aggregates nested inside their arguments still need to be
        // computed per group when the query is grouped.
        Expr::Window {
            func,
            partition_by,
            order_by,
            ..
        } => {
            if let Expr::Func(_, args) = &**func {
                for a in args {
                    collect_aggs(a, out);
                }
            }
            for e in partition_by {
                collect_aggs(e, out);
            }
            for (e, _) in order_by {
                collect_aggs(e, out);
            }
        }
        Expr::Row(items) => {
            for it in items {
                collect_aggs(it, out);
            }
        }
        Expr::Subquery(_) | Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Default => {}
    }
}

/// Replace aggregate calls with their computed value for one group.
pub(crate) fn substitute_aggs(e: &Expr, aggs: &HashMap<String, Value>) -> Expr {
    match e {
        Expr::Func(name, args) => {
            if is_aggregate_name(name) {
                if let Some(v) = aggs.get(&expr_text(e)) {
                    return Expr::Lit(v.clone());
                }
                return Expr::Lit(Value::Null);
            }
            Expr::Func(
                name.clone(),
                args.iter().map(|a| substitute_aggs(a, aggs)).collect(),
            )
        }
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(substitute_aggs(l, aggs)),
            *op,
            Box::new(substitute_aggs(r, aggs)),
        ),
        Expr::Not(x) => Expr::Not(Box::new(substitute_aggs(x, aggs))),
        Expr::Neg(x) => Expr::Neg(Box::new(substitute_aggs(x, aggs))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(substitute_aggs(x, aggs)), *n),
        Expr::Like(a, b, n) => Expr::Like(
            Box::new(substitute_aggs(a, aggs)),
            Box::new(substitute_aggs(b, aggs)),
            *n,
        ),
        Expr::In(a, list, n) => Expr::In(
            Box::new(substitute_aggs(a, aggs)),
            list.iter().map(|i| substitute_aggs(i, aggs)).collect(),
            *n,
        ),
        Expr::Between(a, b, c, n) => Expr::Between(
            Box::new(substitute_aggs(a, aggs)),
            Box::new(substitute_aggs(b, aggs)),
            Box::new(substitute_aggs(c, aggs)),
            *n,
        ),
        Expr::Case {
            operand,
            whens,
            default,
        } => Expr::Case {
            operand: operand.as_ref().map(|o| Box::new(substitute_aggs(o, aggs))),
            whens: whens
                .iter()
                .map(|(c, v)| (substitute_aggs(c, aggs), substitute_aggs(v, aggs)))
                .collect(),
            default: default.as_ref().map(|d| Box::new(substitute_aggs(d, aggs))),
        },
        Expr::Cast(x, ty) => Expr::Cast(Box::new(substitute_aggs(x, aggs)), *ty),
        Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } => {
            let new_func = match &**func {
                Expr::Func(n, args) => Expr::Func(
                    n.clone(),
                    args.iter().map(|a| substitute_aggs(a, aggs)).collect(),
                ),
                other => substitute_aggs(other, aggs),
            };
            Expr::Window {
                func: Box::new(new_func),
                partition_by: partition_by.iter().map(|e| substitute_aggs(e, aggs)).collect(),
                order_by: order_by
                    .iter()
                    .map(|(e, a)| (substitute_aggs(e, aggs), *a))
                    .collect(),
                frame: frame.clone(),
            }
        }
        Expr::InSubquery { lhs, sub, negated } => Expr::InSubquery {
            lhs: Box::new(substitute_aggs(lhs, aggs)),
            sub: sub.clone(),
            negated: *negated,
        },
        Expr::Row(items) => Expr::Row(items.iter().map(|it| substitute_aggs(it, aggs)).collect()),
        other => other.clone(),
    }
}

pub(crate) fn aggregate_specs(items: &[SelectItem], having: &Option<Expr>) -> Vec<Expr> {
    let mut specs = Vec::new();
    for item in items {
        if let SelectItem::Expr(e, _) = item {
            collect_aggs(e, &mut specs);
        }
    }
    if let Some(h) = having {
        collect_aggs(h, &mut specs);
    }
    specs
}

/// Aggregate calls from SELECT items, HAVING and expression ORDER BY keys.
pub(crate) fn select_aggregate_specs(sel: &SelectStmt) -> Vec<Expr> {
    let mut specs = aggregate_specs(&sel.items, &sel.having);
    for (name, _) in &sel.order {
        if name.starts_with("__expr:") {
            if let Ok(e) = yasql_sql::parser::parse_order_expr_sql(name) {
                collect_aggs(&e, &mut specs);
            }
        }
    }
    specs
}


/// Replace select-list aliases in HAVING/GROUP expressions when they do not
/// resolve as source columns (MySQL allows aliases in HAVING).
pub(crate) fn substitute_select_aliases(e: &Expr, items: &[SelectItem], cols: &[Column]) -> Expr {
    match e {
        Expr::Col(name) => {
            if resolve_column(cols, name).is_err() {
                if let Some(expr) = items.iter().find_map(|it| match it {
                    SelectItem::Expr(ex, Some(alias)) if alias.eq_ignore_ascii_case(name) => {
                        Some(ex.clone())
                    }
                    _ => None,
                }) {
                    return expr;
                }
            }
            e.clone()
        }
        Expr::Func(n, args) => Expr::Func(
            n.clone(),
            args.iter()
                .map(|a| substitute_select_aliases(a, items, cols))
                .collect(),
        ),
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(substitute_select_aliases(l, items, cols)),
            *op,
            Box::new(substitute_select_aliases(r, items, cols)),
        ),
        Expr::Not(x) => Expr::Not(Box::new(substitute_select_aliases(x, items, cols))),
        Expr::Neg(x) => Expr::Neg(Box::new(substitute_select_aliases(x, items, cols))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(substitute_select_aliases(x, items, cols)), *n),
        Expr::Like(a, b, n) => Expr::Like(
            Box::new(substitute_select_aliases(a, items, cols)),
            Box::new(substitute_select_aliases(b, items, cols)),
            *n,
        ),
        Expr::In(a, list, n) => Expr::In(
            Box::new(substitute_select_aliases(a, items, cols)),
            list.iter()
                .map(|i| substitute_select_aliases(i, items, cols))
                .collect(),
            *n,
        ),
        Expr::Between(a, b, c, n) => Expr::Between(
            Box::new(substitute_select_aliases(a, items, cols)),
            Box::new(substitute_select_aliases(b, items, cols)),
            Box::new(substitute_select_aliases(c, items, cols)),
            *n,
        ),
        Expr::Case { operand, whens, default } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(substitute_select_aliases(o, items, cols))),
            whens: whens
                .iter()
                .map(|(c, v)| {
                    (
                        substitute_select_aliases(c, items, cols),
                        substitute_select_aliases(v, items, cols),
                    )
                })
                .collect(),
            default: default
                .as_ref()
                .map(|d| Box::new(substitute_select_aliases(d, items, cols))),
        },
        Expr::Cast(x, ty) => Expr::Cast(
            Box::new(substitute_select_aliases(x, items, cols)),
            *ty,
        ),
        Expr::Row(items2) => Expr::Row(
            items2
                .iter()
                .map(|it| substitute_select_aliases(it, items, cols))
                .collect(),
        ),
        other => other.clone(),
    }
}

pub(crate) fn resolve_group_by(group_by: &[Expr], items: &[SelectItem]) -> SqlResult<Vec<Expr>> {
    let mut out = Vec::with_capacity(group_by.len());
    for e in group_by {
        if let Expr::Lit(Value::Int(n)) = e {
            let idx = *n as usize;
            if idx >= 1 && idx <= items.len() {
                out.push(match &items[idx - 1] {
                    SelectItem::Col(name) => Expr::Col(name.clone()),
                    SelectItem::Expr(ex, _) => ex.clone(),
                    SelectItem::Star | SelectItem::StarOf(_) => Expr::Star,
                });
                continue;
            }
        }
        if let Expr::Col(name) = e {
            if let Some(expr) = items.iter().find_map(|it| match it {
                SelectItem::Expr(ex, Some(alias)) if alias.eq_ignore_ascii_case(name) => {
                    Some(ex.clone())
                }
                _ => None,
            }) {
                out.push(expr);
                continue;
            }
        }
        out.push(e.clone());
    }
    Ok(out)
}

pub(crate) fn compute_aggregate(
    access: &mut dyn TableAccess,
    spec: &Expr,
    idxs: &[usize],
    rows: &[StoredRow],
    cols: &[Column],
    session: &mut Session,
) -> SqlResult<Value> {
    let (name, args) = match spec {
        Expr::Func(n, a) => (n.to_ascii_uppercase(), a),
        _ => return Ok(Value::Null),
    };

    match name.as_str() {
        "COUNT" => match args.as_slice() {
            [Expr::Star] => Ok(Value::Int(idxs.len() as i64)),
            [Expr::Func(f, inner)] if f == "__DISTINCT" => {
                if inner.iter().any(|e| matches!(e, Expr::Star)) {
                    return Ok(Value::Int(idxs.len() as i64));
                }
                let mut seen = HashSet::new();
                for i in idxs {
                    let mut parts = Vec::with_capacity(inner.len());
                    let mut has_null = false;
                    for e in inner {
                        let v = eval_expr(access, e, cols, &rows[*i].values, session)?;
                        if v.is_null() {
                            has_null = true;
                            break;
                        }
                        let conn_coll = connection_collation(session);
                        parts.push(collation_dedup_key(&v, e, cols, &conn_coll)?);
                    }
                    if !has_null {
                        seen.insert(parts.join("|"));
                    }
                }
                Ok(Value::Int(seen.len() as i64))
            }
            [e] => {
                let mut n = 0i64;
                for i in idxs {
                    if !eval_expr(access, e, cols, &rows[*i].values, session)?.is_null() {
                        n += 1;
                    }
                }
                Ok(Value::Int(n))
            }
            _ => Err(MysqlError::new(
                1305,
                "42000",
                "COUNT() expects one argument",
            )),
        },
        "SUM" | "AVG" | "MIN" | "MAX" => {
            let distinct = matches!(args.as_slice(), [Expr::Func(f, _)] if f == "__DISTINCT");
            let e = match args.first() {
                Some(Expr::Func(f, inner)) if f == "__DISTINCT" => {
                    inner.first().unwrap_or(&Expr::Star)
                }
                Some(e) => e,
                None => {
                    return Err(MysqlError::new(
                        1305,
                        "42000",
                        format!("{}() expects one argument", name),
                    ))
                }
            };
            let mut values: Vec<Value> = Vec::new();
            let mut seen = HashSet::new();
            for i in idxs {
                let v = eval_expr(access, e, cols, &rows[*i].values, session)?;
                if v.is_null() {
                    continue;
                }
                let conn_coll = connection_collation(session);
                if distinct && !seen.insert(collation_dedup_key(&v, e, cols, &conn_coll)?) {
                    continue;
                }
                values.push(v);
            }
            if values.is_empty() {
                return Ok(Value::Null);
            }
            match name.as_str() {
                "MIN" => Ok(values
                    .into_iter()
                    .reduce(|a, b| {
                        if cmp_values(&a, &b) == Some(Ordering::Greater) {
                            b
                        } else {
                            a
                        }
                    })
                    .unwrap_or(Value::Null)),
                "MAX" => Ok(values
                    .into_iter()
                    .reduce(|a, b| {
                        if cmp_values(&a, &b) == Some(Ordering::Less) {
                            b
                        } else {
                            a
                        }
                    })
                    .unwrap_or(Value::Null)),
                "SUM" => {
                    if values.iter().all(|v| matches!(v, Value::Int(_))) {
                        let sum: i64 = values.iter().filter_map(|v| v.as_i64()).sum();
                        Ok(Value::Int(sum))
                    } else {
                        let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                        Ok(Value::Double(sum))
                    }
                }
                _ => {
                    let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                    Ok(Value::Double(sum / values.len() as f64))
                }
            }
        }
        "FIRST" | "LAST" => {
            let e = match args.first() {
                Some(Expr::Func(f, inner)) if f == "__DISTINCT" => {
                    inner.first().unwrap_or(&Expr::Star)
                }
                Some(e) => e,
                None => return Ok(Value::Null),
            };
            let iter: Box<dyn Iterator<Item = &usize>> = if name == "FIRST" {
                Box::new(idxs.iter())
            } else {
                Box::new(idxs.iter().rev())
            };
            for i in iter {
                let v = eval_expr(access, e, cols, &rows[*i].values, session)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        "STD" | "STDDEV" | "STDDEV_POP" | "STDDEV_SAMP" | "VARIANCE" | "VAR_POP"
        | "VAR_SAMP" => {
            let e = match args.first() {
                Some(Expr::Func(f, inner)) if f == "__DISTINCT" => {
                    inner.first().unwrap_or(&Expr::Star)
                }
                Some(e) => e,
                None => return Err(MysqlError::new(1305, "42000", format!("{}() expects one argument", name))),
            };
            let mut vals = Vec::new();
            for i in idxs {
                let v = eval_expr(access, e, cols, &rows[*i].values, session)?;
                if let Some(f) = v.as_f64() {
                    vals.push(f);
                }
            }
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let n = vals.len() as f64;
            let mean = vals.iter().sum::<f64>() / n;
            let sq: f64 = vals.iter().map(|x| (x - mean) * (x - mean)).sum();
            let sample = matches!(name.as_str(), "STDDEV_SAMP" | "VAR_SAMP" | "STDDEV" | "STD");
            let variance = if sample {
                if vals.len() < 2 {
                    return Ok(Value::Null);
                }
                sq / (n - 1.0)
            } else {
                sq / n
            };
            if name.contains("STDDEV") || name == "STD" {
                Ok(Value::Double(variance.sqrt()))
            } else {
                Ok(Value::Double(variance))
            }
        }
        "BIT_AND" | "BIT_OR" | "BIT_XOR" => {
            let e = match args.first() {
                Some(Expr::Func(f, inner)) if f == "__DISTINCT" => {
                    inner.first().unwrap_or(&Expr::Star)
                }
                Some(e) => e,
                None => return Ok(Value::Null),
            };
            let mut acc: u64 = if name == "BIT_AND" { u64::MAX } else { 0 };
            let mut any = false;
            for i in idxs {
                let v = eval_expr(access, e, cols, &rows[*i].values, session)?;
                if v.is_null() {
                    continue;
                }
                any = true;
                let x = v.as_i64().unwrap_or(0) as u64;
                match name.as_str() {
                    "BIT_AND" => acc &= x,
                    "BIT_OR" => acc |= x,
                    _ => acc ^= x,
                }
            }
            if !any && name != "BIT_AND" {
                return Ok(Value::Int(0));
            }
            Ok(Value::Int(acc as i64))
        }
        "GROUP_CONCAT" => {
            let mut distinct = false;
            let mut sep = ",".to_string();
            let mut order_exprs: Vec<(Expr, bool)> = Vec::new();
            let mut val_exprs: Vec<&Expr> = Vec::new();
            for a in args {
                match a {
                    Expr::Func(n, inner) if n == "__GC_DISTINCT" => distinct = true,
                    Expr::Func(n, inner) if n == "__GC_SEP" => {
                        if let Some(Expr::Lit(Value::Str(s))) = inner.first() {
                            sep = s.clone();
                        }
                    }
                    Expr::Func(n, inner) if n == "__GC_ORDER" => {
                        for it in inner {
                            if let Expr::Func(m, pair) = it {
                                if m == "__GC_ORD_ITEM" && pair.len() == 2 {
                                    let asc = matches!(pair.get(1), Some(Expr::Lit(Value::Int(v))) if *v != 0);
                                    order_exprs.push((pair[0].clone(), asc));
                                }
                            }
                        }
                    }
                    other => val_exprs.push(other),
                }
            }
            let mut items: Vec<(Vec<Value>, String)> = Vec::new();
            let mut seen = HashSet::new();
            for i in idxs {
                let row_vals = &rows[*i].values;
                let mut has_null = false;
                let mut text = String::new();
                for e in &val_exprs {
                    let v = eval_expr(access, e, cols, row_vals, session)?;
                    if v.is_null() {
                        has_null = true;
                        break;
                    }
                    text.push_str(&v.to_text().unwrap_or_default());
                }
                if has_null {
                    continue;
                }
                if distinct && !seen.insert(text.clone()) {
                    continue;
                }
                let mut keys = Vec::new();
                for (oe, _) in &order_exprs {
                    keys.push(eval_expr(access, oe, cols, row_vals, session)?);
                }
                items.push((keys, text));
            }
            if !order_exprs.is_empty() {
                items.sort_by(|a, b| {
                    for (k, (_, asc)) in order_exprs.iter().enumerate() {
                        let o = cmp_for_sort(&a.0[k], &b.0[k]);
                        if o != Ordering::Equal {
                            return if *asc { o } else { o.reverse() };
                        }
                    }
                    Ordering::Equal
                });
            }
            if items.is_empty() {
                Ok(Value::Null)
            } else {
                Ok(Value::Str(items.into_iter().map(|(_, s)| s).collect::<Vec<_>>().join(&sep)))
            }
        }
        "ANY_VALUE" => {
            if let Some(i) = idxs.first() {
                if let Some(e) = args.first() {
                    return eval_expr(access, e, cols, &rows[*i].values, session);
                }
            }
            Ok(Value::Null)
        }
        _ => Ok(Value::Null),
    }
}
