use super::*;

pub(crate) fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT" | "SUM" | "AVG" | "MIN" | "MAX" | "ANY_VALUE"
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
        Expr::Subquery(_) | Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) => {}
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

pub(crate) fn resolve_group_by(group_by: &[Expr], items: &[SelectItem]) -> SqlResult<Vec<Expr>> {
    let mut out = Vec::with_capacity(group_by.len());
    for e in group_by {
        if let Expr::Lit(Value::Int(n)) = e {
            let idx = *n as usize;
            if idx >= 1 && idx <= items.len() {
                out.push(match &items[idx - 1] {
                    SelectItem::Col(name) => Expr::Col(name.clone()),
                    SelectItem::Expr(ex, _) => ex.clone(),
                    SelectItem::Star => Expr::Star,
                });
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
                let e = inner.first().unwrap_or(&Expr::Star);
                let mut seen = HashSet::new();
                for i in idxs {
                    let v = eval_expr(access, e, cols, &rows[*i].values, session)?;
                    if !v.is_null() {
                        seen.insert(dedup_key(&v));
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
                if distinct && !seen.insert(dedup_key(&v)) {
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
