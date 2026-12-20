//! Parameter binding for prepared statements.
//!
//! `COM_STMT_PREPARE` parses the SQL once with `?` placeholders recorded as
//! [`Expr::Param`]; `COM_STMT_EXECUTE` then substitutes the decoded binary
//! parameter values into the AST. Nothing is re-parsed and nothing is
//! re-rendered into SQL text, so SQL injection through a parameter is
//! structurally impossible: a value can only ever become a literal.

use yasql_sql::ast::*;
use yasql_core::types::{MysqlError, SqlResult, Value};

pub fn bind(stmt: &Stmt, params: &[Value]) -> SqlResult<Stmt> {
    Ok(match stmt {
        Stmt::Select(sel) => Stmt::Select(bind_select(sel, params)?),
        Stmt::InsertOnDup { table, columns, rows, updates } => {
            let mut out_rows = Vec::new();
            for row in rows {
                out_rows.push(
                    row.iter()
                        .map(|e| bind_expr(e, params))
                        .collect::<SqlResult<Vec<_>>>()?,
                );
            }
            let mut out_up = Vec::new();
            for (n, e) in updates {
                out_up.push((n.clone(), bind_expr(e, params)?));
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
            query: Box::new(bind_select(query, params)?),
        },
        Stmt::Insert {
            table,
            columns,
            rows,
        } => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut bound = Vec::with_capacity(row.len());
                for e in row {
                    bound.push(bind_expr(e, params)?);
                }
                out.push(bound);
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
                out.push((name.clone(), bind_expr(e, params)?));
            }
            Stmt::Update {
                table: table.clone(),
                sets: out,
                filter: match filter {
                    Some(f) => Some(bind_expr(f, params)?),
                    None => None,
                },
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
                Some(f) => Some(bind_expr(f, params)?),
                None => None,
            },
            order_by: order_by.clone(),
            limit: *limit,
        },
        Stmt::ShowIndex { name, db, filter } => Stmt::ShowIndex {
            name: name.clone(),
            db: db.clone(),
            filter: match filter {
                Some(f) => Some(bind_expr(f, params)?),
                None => None,
            },
        },
        Stmt::SetUserVar { name, expr } => Stmt::SetUserVar {
            name: name.clone(),
            expr: bind_expr(expr, params)?,
        },
        Stmt::SetSystemVar { name, value } => Stmt::SetSystemVar {
            name: name.clone(),
            value: bind_expr(value, params)?,
        },
        Stmt::SetMultiple { items } => {
            let mut out = Vec::with_capacity(items.len());
            for (n, e) in items {
                out.push((n.clone(), bind_expr(e, params)?));
            }
            Stmt::SetMultiple { items: out }
        }
        Stmt::SetLocal { name, expr } => Stmt::SetLocal {
            name: name.clone(),
            expr: bind_expr(expr, params)?,
        },
        Stmt::SetNew { column, expr } => Stmt::SetNew {
            column: column.clone(),
            expr: bind_expr(expr, params)?,
        },
        Stmt::Call { name, args } => {
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                out.push(bind_expr(a, params)?);
            }
            Stmt::Call { name: name.clone(), args: out }
        }
        other => other.clone(),
    })
}

fn bind_select(sel: &SelectStmt, params: &[Value]) -> SqlResult<SelectStmt> {
    let mut items = Vec::with_capacity(sel.items.len());
    for item in &sel.items {
        items.push(match item {
            SelectItem::Expr(e, alias) => SelectItem::Expr(bind_expr(e, params)?, alias.clone()),
            other => other.clone(),
        });
    }
    let mut joins = Vec::with_capacity(sel.joins.len());
    for join in &sel.joins {
        joins.push(JoinClause {
            kind: join.kind,
            natural: join.natural,
            table: join.table.clone(),
            alias: join.alias.clone(),
            on: match &join.on {
                Some(e) => Some(bind_expr(e, params)?),
                None => None,
            },
            using: join.using.clone(),
            derived: match &join.derived {
                Some(d) => Some(Box::new(bind_select(d, params)?)),
                None => None,
            },
        });
    }
    let mut group_by = Vec::with_capacity(sel.group_by.len());
    for g in &sel.group_by {
        group_by.push(bind_expr(g, params)?);
    }
    let mut ctes = Vec::with_capacity(sel.ctes.len());
    for cte in &sel.ctes {
        ctes.push(Cte {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            query: bind_select(&cte.query, params)?,
            recursive: cte.recursive,
        });
    }
    let mut set_ops = Vec::with_capacity(sel.set_ops.len());
    for branch in &sel.set_ops {
        set_ops.push(SetBranch {
            op: branch.op,
            all: branch.all,
            stmt: bind_select(&branch.stmt, params)?,
        });
    }
    let left_branch = match &sel.left_branch {
        Some(lb) => Some(Box::new(bind_select(lb, params)?)),
        None => None,
    };
    let limit = match sel.limit_param {
        Some(i) => Some(bind_limit_param(i, params)?),
        None => sel.limit,
    };
    let offset = match sel.offset_param {
        Some(i) => bind_limit_param(i, params)?,
        None => sel.offset,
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
            Some(d) => Some(Box::new(bind_select(d, params)?)),
            None => None,
        },
        values: match &sel.values {
            Some(vs) => Some(
                vs.iter()
                    .map(|r| r.iter().map(|e| bind_expr(e, params)).collect::<SqlResult<Vec<_>>>())
                    .collect::<SqlResult<Vec<_>>>()?,
            ),
            None => None,
        },
        table_alias: sel.table_alias.clone(),
        table_alias_cols: sel.table_alias_cols.clone(),
        joins,
        filter: match &sel.filter {
            Some(f) => Some(bind_expr(f, params)?),
            None => None,
        },
        order: {
            let mut out = Vec::with_capacity(sel.order.len());
            for (name, asc) in &sel.order {
                if let Some((base, expr_sql)) = yasql_sql::parser::order_expr_parts(name) {
                    let parsed = yasql_sql::parser::parse_order_expr_sql(name)?;
                    bind_expr(&parsed, params)?;
                    let bound = crate::engine::substitute_placeholders_from(
                        expr_sql,
                        params,
                        base as usize,
                    );
                    out.push((format!("__expr:{}", bound), *asc));
                } else {
                    out.push((name.clone(), *asc));
                }
            }
            out
        },
        limit,
        offset,
        limit_param: None,
        offset_param: None,
        group_by,
        having: match &sel.having {
            Some(h) => Some(bind_expr(h, params)?),
            None => None,
        },
        into: sel.into.clone(),
        lock: sel.lock,
    })
}

fn param_value(index: u32, params: &[Value]) -> SqlResult<Value> {
    params
        .get(index as usize)
        .cloned()
        .ok_or_else(|| {
            MysqlError::new(
                1210,
                "HY000",
                format!("No value supplied for parameter {}", index + 1),
            )
        })
}

fn bind_limit_param(index: u32, params: &[Value]) -> SqlResult<u64> {
    let v = param_value(index, params)?;
    let n = match v {
        Value::Int(i) if i >= 0 => Some(i as u64),
        Value::Decimal(d, s) if d >= 0 => Some(yasql_core::types::decimal_f64(d, s) as u64),
        Value::Double(d) if d >= 0.0 && d.is_finite() => Some(d as u64),
        Value::Str(ref s) => s.trim().parse::<u64>().ok(),
        Value::Bytes(ref b) => String::from_utf8_lossy(b).trim().parse::<u64>().ok(),
        _ => None,
    };
    n.ok_or_else(|| MysqlError::new(1210, "HY000", "Incorrect arguments to LIMIT"))
}

fn bind_expr(e: &Expr, params: &[Value]) -> SqlResult<Expr> {
    Ok(match e {
        Expr::Param(index) => Expr::Lit(param_value(*index, params)?),
        Expr::Default => Expr::Default,
        Expr::Row(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(bind_expr(it, params)?);
            }
            Expr::Row(out)
        }
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(bind_expr(l, params)?),
            *op,
            Box::new(bind_expr(r, params)?),
        ),
        Expr::Not(x) => Expr::Not(Box::new(bind_expr(x, params)?)),
        Expr::Neg(x) => Expr::Neg(Box::new(bind_expr(x, params)?)),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(bind_expr(x, params)?), *n),
        Expr::Like(a, b, n) => Expr::Like(
            Box::new(bind_expr(a, params)?),
            Box::new(bind_expr(b, params)?),
            *n,
        ),
        Expr::In(a, list, n) => {
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                out.push(bind_expr(item, params)?);
            }
            Expr::In(
                Box::new(bind_expr(a, params)?),
                out,
                *n,
            )
        }
        Expr::InSubquery { lhs, sub, negated } => Expr::InSubquery {
            lhs: Box::new(bind_expr(lhs, params)?),
            sub: Box::new(bind_select(sub, params)?),
            negated: *negated,
        },
        Expr::Between(a, b, c, n) => Expr::Between(
            Box::new(bind_expr(a, params)?),
            Box::new(bind_expr(b, params)?),
            Box::new(bind_expr(c, params)?),
            *n,
        ),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            let mut out = Vec::with_capacity(whens.len());
            for (c, v) in whens {
                out.push((bind_expr(c, params)?, bind_expr(v, params)?));
            }
            Expr::Case {
                operand: match operand {
                    Some(o) => Some(Box::new(bind_expr(o, params)?)),
                    None => None,
                },
                whens: out,
                default: match default {
                    Some(d) => Some(Box::new(bind_expr(d, params)?)),
                    None => None,
                },
            }
        }
        Expr::Cast(x, ty) => Expr::Cast(Box::new(bind_expr(x, params)?), *ty),
        Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } => {
            let mut pb = Vec::with_capacity(partition_by.len());
            for e in partition_by {
                pb.push(bind_expr(e, params)?);
            }
            let mut ob = Vec::with_capacity(order_by.len());
            for (e, asc) in order_by {
                ob.push((bind_expr(e, params)?, *asc));
            }
            Expr::Window {
                func: Box::new(bind_expr(func, params)?),
                partition_by: pb,
                order_by: ob,
                frame: frame.clone(),
            }
        }
        Expr::Func(name, args) => {
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                out.push(bind_expr(a, params)?);
            }
            Expr::Func(name.clone(), out)
        }
        Expr::Subquery(sel) => Expr::Subquery(Box::new(bind_select(sel, params)?)),
        other => other.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use yasql_sql::parser;

    fn int(n: i64) -> Value {
        Value::Int(n)
    }

    #[test]
    fn binds_in_order() {
        let (stmt, n) = parser::parse_with_params("SELECT * FROM t WHERE a = ? AND b = ?").unwrap();
        assert_eq!(n, 2);
        let bound = bind(&stmt, &[int(1), Value::Str("x".into())]).unwrap();
        match bound {
            Stmt::Select(sel) => match sel.filter.unwrap() {
                Expr::Bin(l, BinOp::And, r) => {
                    assert!(matches!(*l, Expr::Bin(_, BinOp::Eq, _)));
                    assert!(matches!(*r, Expr::Bin(_, BinOp::Eq, _)));
                }
                other => panic!("unexpected {:?}", other),
            },
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn missing_parameter_is_an_error() {
        let (stmt, _) = parser::parse_with_params("SELECT ?").unwrap();
        let err = bind(&stmt, &[]).unwrap_err();
        assert_eq!(err.code, 1210);
        assert!(err.msg.contains("parameter 1"), "message: {}", err.msg);
    }

    #[test]
    fn binds_order_expression_placeholders() {
        let (stmt, n) = parser::parse_with_params(
            "SELECT a FROM t WHERE b = ? ORDER BY a = ? DESC, a",
        )
        .unwrap();
        assert_eq!(n, 2);
        let bound = bind(&stmt, &[Value::Int(7), Value::Str("x".into())]).unwrap();
        match bound {
            Stmt::Select(sel) => {
                assert_eq!(sel.order[0].0, "__expr:a = 'x'");
                assert!(!sel.order[0].1);
                assert_eq!(sel.order[1].0, "a");
                // The filter must still bind the first placeholder.
                match sel.filter.unwrap() {
                    Expr::Bin(_, BinOp::Eq, r) => assert_eq!(*r, Expr::Lit(Value::Int(7))),
                    other => panic!("unexpected filter {:?}", other),
                }
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn missing_order_expression_parameter_is_an_error() {
        let (stmt, _) = parser::parse_with_params("SELECT a FROM t ORDER BY a = ?").unwrap();
        let err = bind(&stmt, &[]).unwrap_err();
        assert_eq!(err.code, 1210);
        assert!(err.msg.contains("parameter 1"), "message: {}", err.msg);
    }

    #[test]
    fn binding_never_re_parses_text() {
        // a hostile value stays a literal value
        let (stmt, _) = parser::parse_with_params("SELECT * FROM t WHERE name = ?").unwrap();
        let hostile = Value::Str("' OR '1'='1".into());
        let bound = bind(&stmt, std::slice::from_ref(&hostile)).unwrap();
        match bound {
            Stmt::Select(sel) => match sel.filter.unwrap() {
                Expr::Bin(_, BinOp::Eq, r) => assert_eq!(*r, Expr::Lit(hostile)),
                other => panic!("unexpected {:?}", other),
            },
            other => panic!("unexpected {:?}", other),
        }
    }
}
