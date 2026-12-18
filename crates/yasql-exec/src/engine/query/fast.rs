use super::*;

/// Compiled row filter used on the storage scan path: resolves column names
/// once and evaluates simple comparisons/boolean combinations without
/// allocating. Anything else falls back to the generic evaluator.
pub(crate) enum FastVal<'a> {
    Col(usize),
    Lit(&'a Value),
}

pub(crate) enum FastPred<'a> {
    Col(usize),
    Const(Option<bool>),
    IsNull(FastVal<'a>, bool),
    Not(Box<FastPred<'a>>),
    Cmp(FastVal<'a>, &'a BinOp, FastVal<'a>),
    And(Box<FastPred<'a>>, Box<FastPred<'a>>),
    Or(Box<FastPred<'a>>, Box<FastPred<'a>>),
    Slow,
}


fn expr_has_collated_column(e: &Expr, cols: &[Column]) -> bool {
    match e {
        Expr::Col(name) => resolve_column(cols, name)
            .ok()
            .and_then(|i| cols.get(i))
            .map(|c| !c.collation.is_empty())
            .unwrap_or(false),
        Expr::Bin(l, _, r) => expr_has_collated_column(l, cols) || expr_has_collated_column(r, cols),
        Expr::Not(x) | Expr::IsNull(x, _) | Expr::Neg(x) => expr_has_collated_column(x, cols),
        _ => false,
    }
}

pub(crate) fn fast_pred_supported(e: &Expr, cols: &[Column]) -> bool {
    if expr_has_collated_column(e, cols) {
        return false;
    }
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

pub(crate) fn fast_val_temporal(e: &Expr, cols: &[Column]) -> bool {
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
        Expr::Lit(v) => FastPred::Const(if v.is_null() { None } else { Some(v.truthy()) }),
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
            FastPred::Col(i) => Ok(row.get(*i).and_then(|v| {
                if v.is_null() { None } else { Some(v.truthy()) }
            })),
            FastPred::Const(b) => Ok(*b),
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
                match yasql_core::types::cmp_values(lv, rv) {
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

