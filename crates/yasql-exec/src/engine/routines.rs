use super::*;

// -- trigger / routine helpers ---------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum Flow {
    Normal,
    Leave(String),
    Iterate(String),
    Return(Value),
}

pub(crate) fn substitute_locals_expr(e: &Expr, locals: &HashMap<String, Value>) -> Expr {
    match e {
        Expr::Col(name) if !name.contains('.') => {
            if let Some(v) = locals.get(&name.to_ascii_lowercase()) {
                Expr::Lit(v.clone())
            } else {
                e.clone()
            }
        }
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(substitute_locals_expr(l, locals)),
            *op,
            Box::new(substitute_locals_expr(r, locals)),
        ),
        Expr::Not(x) => Expr::Not(Box::new(substitute_locals_expr(x, locals))),
        Expr::Neg(x) => Expr::Neg(Box::new(substitute_locals_expr(x, locals))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(substitute_locals_expr(x, locals)), *n),
        Expr::Like(a, b, n) => Expr::Like(
            Box::new(substitute_locals_expr(a, locals)),
            Box::new(substitute_locals_expr(b, locals)),
            *n,
        ),
        Expr::In(a, list, n) => Expr::In(
            Box::new(substitute_locals_expr(a, locals)),
            list.iter()
                .map(|x| substitute_locals_expr(x, locals))
                .collect(),
            *n,
        ),
        Expr::Between(a, b, c, n) => Expr::Between(
            Box::new(substitute_locals_expr(a, locals)),
            Box::new(substitute_locals_expr(b, locals)),
            Box::new(substitute_locals_expr(c, locals)),
            *n,
        ),
        Expr::Func(name, args) => Expr::Func(
            name.clone(),
            args.iter()
                .map(|x| substitute_locals_expr(x, locals))
                .collect(),
        ),
        Expr::Case {
            operand,
            whens,
            default,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(substitute_locals_expr(o, locals))),
            whens: whens
                .iter()
                .map(|(c, v)| {
                    (
                        substitute_locals_expr(c, locals),
                        substitute_locals_expr(v, locals),
                    )
                })
                .collect(),
            default: default
                .as_ref()
                .map(|d| Box::new(substitute_locals_expr(d, locals))),
        },
        Expr::Cast(x, ty) => Expr::Cast(Box::new(substitute_locals_expr(x, locals)), *ty),
        Expr::InSubquery { lhs, sub, negated } => Expr::InSubquery {
            lhs: Box::new(substitute_locals_expr(lhs, locals)),
            sub: sub.clone(),
            negated: *negated,
        },
        Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } => Expr::Window {
            func: Box::new(substitute_locals_expr(func, locals)),
            partition_by: partition_by
                .iter()
                .map(|x| substitute_locals_expr(x, locals))
                .collect(),
            order_by: order_by
                .iter()
                .map(|(x, a)| (substitute_locals_expr(x, locals), *a))
                .collect(),
            frame: frame.clone(),
        },
        other => other.clone(),
    }
}

pub(crate) fn map_select_exprs<F>(sel: &SelectStmt, f: &mut F) -> SqlResult<SelectStmt>
where
    F: FnMut(&Expr) -> SqlResult<Expr>,
{
    let mut items = Vec::with_capacity(sel.items.len());
    for it in &sel.items {
        items.push(match it {
            SelectItem::Expr(e, a) => SelectItem::Expr(f(e)?, a.clone()),
            SelectItem::Col(name) if !name.contains('.') => {
                let mapped = f(&Expr::Col(name.clone()))?;
                match mapped {
                    Expr::Col(n) => SelectItem::Col(n),
                    other => SelectItem::Expr(other, Some(name.clone())),
                }
            }
            other => other.clone(),
        });
    }
    let mut joins = Vec::with_capacity(sel.joins.len());
    for j in &sel.joins {
        joins.push(JoinClause {
            kind: j.kind,
            natural: j.natural,
            table: j.table.clone(),
            alias: j.alias.clone(),
            on: match &j.on {
                Some(e) => Some(f(e)?),
                None => None,
            },
            using: j.using.clone(),
            derived: match &j.derived {
                Some(d) => Some(Box::new(map_select_exprs(d, f)?)),
                None => None,
            },
        });
    }
    let mut group_by = Vec::with_capacity(sel.group_by.len());
    for g in &sel.group_by {
        group_by.push(f(g)?);
    }
    let mut ctes = Vec::with_capacity(sel.ctes.len());
    for c in &sel.ctes {
        ctes.push(Cte {
            name: c.name.clone(),
            columns: c.columns.clone(),
            query: map_select_exprs(&c.query, f)?,
            recursive: c.recursive,
        });
    }
    let mut set_ops = Vec::with_capacity(sel.set_ops.len());
    for b in &sel.set_ops {
        set_ops.push(SetBranch {
            op: b.op,
            all: b.all,
            stmt: map_select_exprs(&b.stmt, f)?,
        });
    }
    let left_branch = match &sel.left_branch {
        Some(lb) => Some(Box::new(map_select_exprs(lb, f)?)),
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
            Some(d) => Some(Box::new(map_select_exprs(d, f)?)),
            None => None,
        },
        values: match &sel.values {
            Some(vs) => Some(
                vs.iter()
                    .map(|r| r.iter().map(&mut *f).collect::<SqlResult<Vec<_>>>())
                    .collect::<SqlResult<Vec<_>>>()?,
            ),
            None => None,
        },
        table_alias: sel.table_alias.clone(),
        table_alias_cols: sel.table_alias_cols.clone(),
        joins,
        filter: match &sel.filter {
            Some(e) => Some(f(e)?),
            None => None,
        },
        order: sel.order.clone(),
        limit: sel.limit,
        offset: sel.offset,
        limit_param: sel.limit_param,
        offset_param: sel.offset_param,
        group_by,
        having: match &sel.having {
            Some(e) => Some(f(e)?),
            None => None,
        },
        into: sel.into.clone(),
        lock: sel.lock,
    })
}

pub(crate) fn map_stmt_exprs<F>(stmt: &Stmt, f: &mut F) -> SqlResult<Stmt>
where
    F: FnMut(&Expr) -> SqlResult<Expr>,
{
    Ok(match stmt {
        Stmt::Insert {
            table,
            columns,
            rows,
        } => {
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let mut nr = Vec::with_capacity(r.len());
                for e in r {
                    nr.push(f(e)?);
                }
                out.push(nr);
            }
            Stmt::Insert {
                table: table.clone(),
                columns: columns.clone(),
                rows: out,
            }
        }
        Stmt::Select(sel) => Stmt::Select(map_select_exprs(sel, f)?),
        Stmt::Update {
            table,
            sets,
            filter,
            order_by,
            limit,
        } => {
            let mut ns = Vec::with_capacity(sets.len());
            for (n, e) in sets {
                ns.push((n.clone(), f(e)?));
            }
            Stmt::Update {
                table: table.clone(),
                sets: ns,
                filter: match filter {
                    Some(e) => Some(f(e)?),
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
                Some(e) => Some(f(e)?),
                None => None,
            },
            order_by: order_by.clone(),
            limit: *limit,
        },
        Stmt::Call { name, args } => {
            let mut na = Vec::with_capacity(args.len());
            for a in args {
                na.push(f(a)?);
            }
            Stmt::Call {
                name: name.clone(),
                args: na,
            }
        }
        Stmt::SetNew { column, expr } => Stmt::SetNew {
            column: column.clone(),
            expr: f(expr)?,
        },
        Stmt::SetUserVar { name, expr } => Stmt::SetUserVar {
            name: name.clone(),
            expr: f(expr)?,
        },
        Stmt::SetLocal { name, expr } => Stmt::SetLocal {
            name: name.clone(),
            expr: f(expr)?,
        },
        Stmt::Block { label, stmts } => {
            let mut ns = Vec::with_capacity(stmts.len());
            for s in stmts {
                ns.push(map_stmt_exprs(s, f)?);
            }
            Stmt::Block {
                label: label.clone(),
                stmts: ns,
            }
        }
        Stmt::Declare { vars } => {
            let mut nv = Vec::with_capacity(vars.len());
            for (n, t, d) in vars {
                nv.push((
                    n.clone(),
                    *t,
                    match d {
                        Some(e) => Some(f(e)?),
                        None => None,
                    },
                ));
            }
            Stmt::Declare { vars: nv }
        }
        Stmt::If {
            branches,
            else_branch,
        } => {
            let mut nb = Vec::with_capacity(branches.len());
            for (c, body) in branches {
                let nc = f(c)?;
                let mut nbody = Vec::new();
                for s in body {
                    nbody.push(map_stmt_exprs(s, f)?);
                }
                nb.push((nc, nbody));
            }
            let mut ne = Vec::new();
            for s in else_branch {
                ne.push(map_stmt_exprs(s, f)?);
            }
            Stmt::If {
                branches: nb,
                else_branch: ne,
            }
        }
        Stmt::While { label, cond, body } => {
            let nc = f(cond)?;
            let mut nb = Vec::new();
            for s in body {
                nb.push(map_stmt_exprs(s, f)?);
            }
            Stmt::While {
                label: label.clone(),
                cond: nc,
                body: nb,
            }
        }
        Stmt::Return(e) => Stmt::Return(f(e)?),
        other => other.clone(),
    })
}

pub(crate) fn substitute_locals_stmt(stmt: &Stmt, locals: &HashMap<String, Value>) -> SqlResult<Stmt> {
    map_stmt_exprs(stmt, &mut |e| Ok(substitute_locals_expr(e, locals)))
}

pub(crate) fn substitute_trigger_expr(
    e: &Expr,
    schema: &TableSchema,
    old: Option<&[Value]>,
    new: Option<&[Value]>,
) -> SqlResult<Expr> {
    match e {
        Expr::Col(name) => {
            if let Some((qual, col)) = name.split_once('.') {
                if qual.eq_ignore_ascii_case("new") || qual.eq_ignore_ascii_case("old") {
                    let idx = find_column(&schema.columns, col).ok_or_else(|| {
                        MysqlError::new(
                            1054,
                            "42S22",
                            format!("Unknown column '{}' in 'field list'", name),
                        )
                    })?;
                    let row = if qual.eq_ignore_ascii_case("new") {
                        new.ok_or_else(|| {
                            MysqlError::new(
                                1363,
                                "HY000",
                                "There is no NEW row in on DELETE trigger",
                            )
                        })?
                    } else {
                        old.ok_or_else(|| {
                            MysqlError::new(
                                1363,
                                "HY000",
                                "There is no OLD row in on INSERT trigger",
                            )
                        })?
                    };
                    return Ok(Expr::Lit(row.get(idx).cloned().unwrap_or(Value::Null)));
                }
            }
            Ok(e.clone())
        }
        Expr::Bin(l, op, r) => Ok(Expr::Bin(
            Box::new(substitute_trigger_expr(l, schema, old, new)?),
            *op,
            Box::new(substitute_trigger_expr(r, schema, old, new)?),
        )),
        Expr::Not(x) => Ok(Expr::Not(Box::new(substitute_trigger_expr(
            x, schema, old, new,
        )?))),
        Expr::Neg(x) => Ok(Expr::Neg(Box::new(substitute_trigger_expr(
            x, schema, old, new,
        )?))),
        Expr::IsNull(x, n) => Ok(Expr::IsNull(
            Box::new(substitute_trigger_expr(x, schema, old, new)?),
            *n,
        )),
        Expr::Like(a, b, n) => Ok(Expr::Like(
            Box::new(substitute_trigger_expr(a, schema, old, new)?),
            Box::new(substitute_trigger_expr(b, schema, old, new)?),
            *n,
        )),
        Expr::In(a, list, n) => {
            let mut out = Vec::with_capacity(list.len());
            for x in list {
                out.push(substitute_trigger_expr(x, schema, old, new)?);
            }
            Ok(Expr::In(
                Box::new(substitute_trigger_expr(a, schema, old, new)?),
                out,
                *n,
            ))
        }
        Expr::Between(a, b, c, n) => Ok(Expr::Between(
            Box::new(substitute_trigger_expr(a, schema, old, new)?),
            Box::new(substitute_trigger_expr(b, schema, old, new)?),
            Box::new(substitute_trigger_expr(c, schema, old, new)?),
            *n,
        )),
        Expr::Func(name, args) => {
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                out.push(substitute_trigger_expr(a, schema, old, new)?);
            }
            Ok(Expr::Func(name.clone(), out))
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            let operand = match operand {
                Some(o) => Some(Box::new(substitute_trigger_expr(o, schema, old, new)?)),
                None => None,
            };
            let mut out = Vec::with_capacity(whens.len());
            for (c, v) in whens {
                out.push((
                    substitute_trigger_expr(c, schema, old, new)?,
                    substitute_trigger_expr(v, schema, old, new)?,
                ));
            }
            let default = match default {
                Some(d) => Some(Box::new(substitute_trigger_expr(d, schema, old, new)?)),
                None => None,
            };
            Ok(Expr::Case {
                operand,
                whens: out,
                default,
            })
        }
        Expr::Cast(x, ty) => Ok(Expr::Cast(
            Box::new(substitute_trigger_expr(x, schema, old, new)?),
            *ty,
        )),
        Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } => {
            let func = Box::new(substitute_trigger_expr(func, schema, old, new)?);
            let mut pb = Vec::with_capacity(partition_by.len());
            for p in partition_by {
                pb.push(substitute_trigger_expr(p, schema, old, new)?);
            }
            let mut ob = Vec::with_capacity(order_by.len());
            for (o, a) in order_by {
                ob.push((substitute_trigger_expr(o, schema, old, new)?, *a));
            }
            Ok(Expr::Window {
                func,
                partition_by: pb,
                order_by: ob,
                frame: frame.clone(),
            })
        }
        other => Ok(other.clone()),
    }
}

pub(crate) fn substitute_trigger_stmt(
    stmt: &Stmt,
    schema: &TableSchema,
    old: Option<&[Value]>,
    new: Option<&[Value]>,
) -> SqlResult<Stmt> {
    map_stmt_exprs(stmt, &mut |e| substitute_trigger_expr(e, schema, old, new))
}

pub(crate) fn validate_trigger_refs_expr(e: &Expr, schema: &TableSchema, _timing: &str, event: &str) -> SqlResult<()> {
    match e {
        Expr::Col(name) => {
            if let Some((qual, col)) = name.split_once('.') {
                if qual.eq_ignore_ascii_case("new") || qual.eq_ignore_ascii_case("old") {
                    if qual.eq_ignore_ascii_case("new") && event.eq_ignore_ascii_case("DELETE") {
                        return Err(MysqlError::new(
                            1363,
                            "HY000",
                            "There is no NEW row in on DELETE trigger",
                        ));
                    }
                    if qual.eq_ignore_ascii_case("old") && event.eq_ignore_ascii_case("INSERT") {
                        return Err(MysqlError::new(
                            1363,
                            "HY000",
                            "There is no OLD row in on INSERT trigger",
                        ));
                    }
                    if find_column(&schema.columns, col).is_none() {
                        return Err(MysqlError::new(
                            1054,
                            "42S22",
                            format!("Unknown column '{}' in 'field list'", name),
                        ));
                    }
                }
            }
            Ok(())
        }
        Expr::Bin(l, _, r) => {
            validate_trigger_refs_expr(l, schema, _timing, event)?;
            validate_trigger_refs_expr(r, schema, _timing, event)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            validate_trigger_refs_expr(x, schema, _timing, event)
        }
        Expr::Like(a, b, _) => {
            validate_trigger_refs_expr(a, schema, _timing, event)?;
            validate_trigger_refs_expr(b, schema, _timing, event)
        }
        Expr::In(a, list, _) => {
            validate_trigger_refs_expr(a, schema, _timing, event)?;
            for x in list {
                validate_trigger_refs_expr(x, schema, _timing, event)?;
            }
            Ok(())
        }
        Expr::Between(a, b, c, _) => {
            validate_trigger_refs_expr(a, schema, _timing, event)?;
            validate_trigger_refs_expr(b, schema, _timing, event)?;
            validate_trigger_refs_expr(c, schema, _timing, event)
        }
        Expr::Func(_, args) => {
            for a in args {
                validate_trigger_refs_expr(a, schema, _timing, event)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            if let Some(o) = operand {
                validate_trigger_refs_expr(o, schema, _timing, event)?;
            }
            for (c, v) in whens {
                validate_trigger_refs_expr(c, schema, _timing, event)?;
                validate_trigger_refs_expr(v, schema, _timing, event)?;
            }
            if let Some(d) = default {
                validate_trigger_refs_expr(d, schema, _timing, event)?;
            }
            Ok(())
        }
        Expr::Window {
            func,
            partition_by,
            order_by,
            ..
        } => {
            validate_trigger_refs_expr(func, schema, _timing, event)?;
            for p in partition_by {
                validate_trigger_refs_expr(p, schema, _timing, event)?;
            }
            for (o, _) in order_by {
                validate_trigger_refs_expr(o, schema, _timing, event)?;
            }
            Ok(())
        }
        Expr::InSubquery { lhs, .. } => validate_trigger_refs_expr(lhs, schema, _timing, event),
        _ => Ok(()),
    }
}

pub(crate) fn validate_trigger_refs_stmt(stmt: &Stmt, schema: &TableSchema, timing: &str, event: &str) -> SqlResult<()> {
    match stmt {
        Stmt::SetNew { column, expr } => {
            if timing.eq_ignore_ascii_case("AFTER") {
                return Err(MysqlError::new(
                    1362,
                    "HY000",
                    "Updating of NEW row is not allowed in after trigger",
                ));
            }
            if event.eq_ignore_ascii_case("DELETE") {
                return Err(MysqlError::new(
                    1363,
                    "HY000",
                    "There is no NEW row in on DELETE trigger",
                ));
            }
            if find_column(&schema.columns, column).is_none() {
                return Err(MysqlError::new(
                    1054,
                    "42S22",
                    format!("Unknown column '{}' in 'NEW'", column),
                ));
            }
            validate_trigger_refs_expr(expr, schema, timing, event)
        }
        Stmt::Insert { rows, .. } => {
            for r in rows {
                for e in r {
                    validate_trigger_refs_expr(e, schema, timing, event)?;
                }
            }
            Ok(())
        }
        Stmt::Update { sets, filter, .. } => {
            for (_, e) in sets {
                validate_trigger_refs_expr(e, schema, timing, event)?;
            }
            if let Some(f) = filter {
                validate_trigger_refs_expr(f, schema, timing, event)?;
            }
            Ok(())
        }
        Stmt::Delete { filter, .. } => {
            if let Some(f) = filter {
                validate_trigger_refs_expr(f, schema, timing, event)?;
            }
            Ok(())
        }
        Stmt::Select(sel) => validate_trigger_refs_select(sel, schema, timing, event),
        Stmt::SetUserVar { expr, .. } | Stmt::SetLocal { expr, .. } => {
            validate_trigger_refs_expr(expr, schema, timing, event)
        }
        Stmt::Call { args, .. } => {
            for a in args {
                validate_trigger_refs_expr(a, schema, timing, event)?;
            }
            Ok(())
        }
        Stmt::Block { stmts, .. } => {
            for s in stmts {
                validate_trigger_refs_stmt(s, schema, timing, event)?;
            }
            Ok(())
        }
        Stmt::Declare { vars } => {
            for (_, _, d) in vars {
                if let Some(e) = d {
                    validate_trigger_refs_expr(e, schema, timing, event)?;
                }
            }
            Ok(())
        }
        Stmt::If {
            branches,
            else_branch,
        } => {
            for (c, body) in branches {
                validate_trigger_refs_expr(c, schema, timing, event)?;
                for s in body {
                    validate_trigger_refs_stmt(s, schema, timing, event)?;
                }
            }
            for s in else_branch {
                validate_trigger_refs_stmt(s, schema, timing, event)?;
            }
            Ok(())
        }
        Stmt::While { cond, body, .. } => {
            validate_trigger_refs_expr(cond, schema, timing, event)?;
            for s in body {
                validate_trigger_refs_stmt(s, schema, timing, event)?;
            }
            Ok(())
        }
        Stmt::Return(e) => validate_trigger_refs_expr(e, schema, timing, event),
        Stmt::CreateTable { .. }
        | Stmt::CreateTableAs { .. }
        | Stmt::CreateTableLike { .. }
        | Stmt::DropTable { .. }
        | Stmt::AlterTable { .. }
        | Stmt::CreateIndex { .. }
        | Stmt::DropIndex { .. } => Err(MysqlError::new(
            1064,
            "42000",
            "DDL statements are not allowed in stored triggers",
        )),
        _ => Ok(()),
    }
}

pub(crate) fn validate_trigger_refs_select(
    sel: &SelectStmt,
    schema: &TableSchema,
    timing: &str,
    event: &str,
) -> SqlResult<()> {
    for it in &sel.items {
        if let SelectItem::Expr(e, _) = it {
            validate_trigger_refs_expr(e, schema, timing, event)?;
        }
    }
    if let Some(f) = &sel.filter {
        validate_trigger_refs_expr(f, schema, timing, event)?;
    }
    if let Some(h) = &sel.having {
        validate_trigger_refs_expr(h, schema, timing, event)?;
    }
    for g in &sel.group_by {
        validate_trigger_refs_expr(g, schema, timing, event)?;
    }
    for j in &sel.joins {
        if let Some(e) = &j.on {
            validate_trigger_refs_expr(e, schema, timing, event)?;
        }
    }
    Ok(())
}

pub(crate) fn exec_create_trigger(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    table: &str,
    timing: &str,
    event: &str,
    body_sql: &str,
) -> SqlResult<Outcome> {
    let logical = split_table(name).1;
    if access
        .list_triggers()
        .iter()
        .any(|t| split_table(&t.name).1.eq_ignore_ascii_case(logical))
    {
        return Err(MysqlError::new(1359, "HY000", "Trigger already exists"));
    }
    let schema = require_schema(&*access, table, session)?;
    let stmts = parser::parse_trigger_body(body_sql)?;
    for s in &stmts {
        validate_trigger_refs_stmt(s, &schema, timing, event)?;
    }
    access.create_trigger(TriggerDef {
        name: name.to_string(),
        table: table.to_string(),
        timing: timing.to_string(),
        event: event.to_string(),
        body_sql: body_sql.to_string(),
    })?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn eval_trigger_expr(
    access: &mut dyn TableAccess,
    session: &mut Session,
    schema: &TableSchema,
    old: Option<&[Value]>,
    new: Option<&[Value]>,
    locals: &HashMap<String, Value>,
    e: &Expr,
) -> SqlResult<Value> {
    let e1 = substitute_locals_expr(e, locals);
    let e2 = substitute_trigger_expr(&e1, schema, old, new)?;
    eval_expr(access, &e2, &schema.columns, new.or(old).unwrap_or(&[]), session)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_trigger_stmts(
    access: &mut dyn TableAccess,
    session: &mut Session,
    schema: &TableSchema,
    timing: &str,
    old: Option<&[Value]>,
    new_row: &mut Option<Vec<Value>>,
    stmts: &[Stmt],
    locals: &mut HashMap<String, Value>,
    types: &mut HashMap<String, DataType>,
) -> SqlResult<Flow> {
    for stmt in stmts {
        match stmt {
            Stmt::Block { stmts, .. } => {
                let flow = exec_trigger_stmts(
                    access, session, schema, timing, old, new_row, stmts, locals, types,
                )?;
                if !matches!(flow, Flow::Normal) {
                    return Ok(flow);
                }
            }
            Stmt::Declare { vars } => {
                for (name, ty, default) in vars {
                    let v = match default {
                        Some(e) => {
                            let v = eval_trigger_expr(
                                access,
                                session,
                                schema,
                                old,
                                new_row.as_deref(),
                                locals,
                                e,
                            )?;
                            coerce_value(v, &Column::new(name, *ty))?
                        }
                        None => Value::Null,
                    };
                    locals.insert(name.to_ascii_lowercase(), v);
                    types.insert(name.to_ascii_lowercase(), *ty);
                }
            }
            Stmt::SetNew { column, expr } => {
                if !timing.eq_ignore_ascii_case("BEFORE") {
                    return Err(MysqlError::new(
                        1362,
                        "HY000",
                        "Updating of NEW row is not allowed in after trigger",
                    ));
                }
                let Some(newv) = new_row.as_mut() else {
                    return Err(MysqlError::new(
                        1363,
                        "HY000",
                        "There is no NEW row in on DELETE trigger",
                    ));
                };
                let idx = find_column(&schema.columns, column).ok_or_else(|| unknown_column(column))?;
                let v = eval_trigger_expr(
                    access,
                    session,
                    schema,
                    old,
                    Some(newv),
                    locals,
                    expr,
                )?;
                newv[idx] = coerce_value(v, &schema.columns[idx])?;
                if !schema.columns[idx].nullable && newv[idx].is_null() {
                    return Err(MysqlError::new(
                        1048,
                        "23000",
                        format!("Column '{}' cannot be null", schema.columns[idx].name),
                    ));
                }
            }
            Stmt::SetLocal { name, expr } => {
                let v = eval_trigger_expr(
                    access,
                    session,
                    schema,
                    old,
                    new_row.as_deref(),
                    locals,
                    expr,
                )?;
                let key = name.to_ascii_lowercase();
                let v = if let Some(ty) = types.get(&key) {
                    coerce_value(v, &Column::new(&key, *ty))?
                } else {
                    v
                };
                locals.insert(key, v);
            }
            Stmt::SetUserVar { name, expr } => {
                let v = eval_trigger_expr(
                    access,
                    session,
                    schema,
                    old,
                    new_row.as_deref(),
                    locals,
                    expr,
                )?;
                session.user_vars.insert(name.clone(), v);
            }
            Stmt::If {
                branches,
                else_branch,
            } => {
                let mut done = false;
                for (cond, body) in branches {
                    let c = substitute_locals_expr(cond, locals);
                    let c = substitute_trigger_expr(&c, schema, old, new_row.as_deref())?;
                    if eval_bool(access, &c, &schema.columns, new_row.as_deref().or(old).unwrap_or(&[]), session)? {
                        let flow = exec_trigger_stmts(
                            access, session, schema, timing, old, new_row, body, locals, types,
                        )?;
                        if !matches!(flow, Flow::Normal) {
                            return Ok(flow);
                        }
                        done = true;
                        break;
                    }
                }
                if !done {
                    let flow = exec_trigger_stmts(
                        access,
                        session,
                        schema,
                        timing,
                        old,
                        new_row,
                        else_branch,
                        locals,
                        types,
                    )?;
                    if !matches!(flow, Flow::Normal) {
                        return Ok(flow);
                    }
                }
            }
            Stmt::While { label, cond, body } => {
                let loop_label = label.clone().map(|s| s.to_ascii_lowercase());
                let mut guard = 0usize;
                loop {
                    guard += 1;
                    if guard > 100_000 {
                        return Err(MysqlError::new(
                            3636,
                            "HY000",
                            "loop iteration limit exceeded",
                        ));
                    }
                    let c = substitute_locals_expr(cond, locals);
                    let c = substitute_trigger_expr(&c, schema, old, new_row.as_deref())?;
                    if !eval_bool(access, &c, &schema.columns, new_row.as_deref().or(old).unwrap_or(&[]), session)? {
                        break;
                    }
                    let flow = exec_trigger_stmts(
                        access, session, schema, timing, old, new_row, body, locals, types,
                    )?;
                    match flow {
                        Flow::Normal => {}
                        Flow::Iterate(l) if loop_label.as_deref() == Some(l.as_str()) => continue,
                        Flow::Leave(l) if loop_label.as_deref() == Some(l.as_str()) => break,
                        other => return Ok(other),
                    }
                }
            }
            Stmt::Leave(l) => return Ok(Flow::Leave(l.to_ascii_lowercase())),
            Stmt::Iterate(l) => return Ok(Flow::Iterate(l.to_ascii_lowercase())),
            Stmt::Return(_) => {
                return Err(MysqlError::new(
                    1320,
                    "42000",
                    "RETURN is only allowed in a FUNCTION",
                ))
            }
            Stmt::Call { name, args } => {
                let mut sub_args = Vec::with_capacity(args.len());
                for a in args {
                    let e1 = substitute_locals_expr(a, locals);
                    let e2 = substitute_trigger_expr(&e1, schema, old, new_row.as_deref())?;
                    sub_args.push(e2);
                }
                exec_call(access, session, name, &sub_args)?;
            }
            Stmt::Select(sel) if sel.into.is_some() => {
                let e1 = substitute_locals_stmt(stmt, locals)?;
                let e2 = substitute_trigger_stmt(&e1, schema, old, new_row.as_deref())?;
                if let Stmt::Select(sel2) = e2 {
                    exec_select_into_values(access, session, &sel2, Some(locals), Some(types))?;
                }
            }
            other => {
                let e1 = substitute_locals_stmt(other, locals)?;
                let e2 = substitute_trigger_stmt(&e1, schema, old, new_row.as_deref())?;
                execute_with(access, session, &e2)?;
            }
        }
    }
    Ok(Flow::Normal)
}

pub(crate) fn fire_triggers(
    access: &mut dyn TableAccess,
    session: &mut Session,
    table_name: &str,
    timing: &str,
    event: &str,
    old: Option<&[Value]>,
    new: Option<&mut Vec<Value>>,
) -> SqlResult<()> {
    let triggers = access.triggers_for_table(table_name);
    let matching: Vec<TriggerDef> = triggers
        .into_iter()
        .filter(|t| {
            t.timing.eq_ignore_ascii_case(timing) && t.event.eq_ignore_ascii_case(event)
        })
        .collect();
    if matching.is_empty() {
        return Ok(());
    }
    let schema = require_schema(&*access, table_name, session)?;
    std::thread_local! {
        static TRIGGER_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let depth = TRIGGER_DEPTH.with(|c| c.get());
    if depth >= 32 {
        return Err(MysqlError::new(
            1442,
            "HY000",
            "Can't update table in stored function/trigger because it is already used by statement which invoked this stored function/trigger.",
        ));
    }
    TRIGGER_DEPTH.with(|c| c.set(depth + 1));
    let mut new_owned: Option<Vec<Value>> = new.as_deref().cloned();
    let result = (|| -> SqlResult<()> {
        for t in &matching {
            let stmts = parser::parse_trigger_body(&t.body_sql)?;
            let mut locals: HashMap<String, Value> = HashMap::new();
            let mut types: HashMap<String, DataType> = HashMap::new();
            let flow = exec_trigger_stmts(
                access,
                session,
                &schema,
                timing,
                old,
                &mut new_owned,
                &stmts,
                &mut locals,
                &mut types,
            )?;
            match flow {
                Flow::Normal => {}
                Flow::Leave(_) | Flow::Iterate(_) => {
                    return Err(MysqlError::new(
                        1243,
                        "HY000",
                        "Unsuitable routine/trigger control statement",
                    ))
                }
                Flow::Return(_) => {
                    return Err(MysqlError::new(
                        1320,
                        "42000",
                        "RETURN is only allowed in a FUNCTION",
                    ))
                }
            }
        }
        Ok(())
    })();
    TRIGGER_DEPTH.with(|c| c.set(depth));
    result?;
    if let Some(slot) = new {
        if let Some(v) = new_owned {
            *slot = v;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) enum OutTarget {
    User(String),
    Local(String),
}

pub(crate) fn exec_create_routine(
    access: &mut dyn TableAccess,
    _session: &Session,
    name: &str,
    kind: &str,
    params_sql: &str,
    returns_sql: &Option<String>,
    body_sql: &str,
) -> SqlResult<Outcome> {
    let _ = parser::parse_routine_params(params_sql)?;
    let _ = parser::parse_routine_body(body_sql)?;
    if kind.eq_ignore_ascii_case("FUNCTION") && returns_sql.is_none() {
        return Err(MysqlError::new(
            1064,
            "42000",
            "FUNCTION requires a RETURNS clause",
        ));
    }
    if let Some(rs) = returns_sql {
        let _ = parser::parse_type_sql(rs)?;
    }
    access.create_routine(RoutineDef {
        name: name.to_string(),
        kind: kind.to_string(),
        params_sql: params_sql.to_string(),
        returns_sql: returns_sql.clone(),
        body_sql: body_sql.to_string(),
    })?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_call(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    args: &[Expr],
) -> SqlResult<Outcome> {
    exec_call_with_locals(access, session, name, args, None)
}

fn exec_call_with_locals(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    args: &[Expr],
    locals: Option<&mut HashMap<String, Value>>,
) -> SqlResult<Outcome> {
    let saved_results = std::mem::take(&mut session.captured_results);
    let result = exec_call_internal(access, session, name, args, locals);
    let results = std::mem::replace(&mut session.captured_results, saved_results);
    match result {
        Ok(()) => {
            if results.is_empty() {
                Ok(Outcome::ok_empty())
            } else {
                Ok(Outcome::Multi { results, error: None })
            }
        }
        Err(e) => {
            if results.is_empty() {
                Err(e)
            } else {
                Ok(Outcome::Multi { results, error: Some(e) })
            }
        }
    }
}

pub(crate) fn exec_call_internal(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    args: &[Expr],
    locals: Option<&mut HashMap<String, Value>>,
) -> SqlResult<()> {
    let routine = access.routine(name, "PROCEDURE").ok_or_else(|| {
        MysqlError::new(
            1305,
            "42000",
            format!("PROCEDURE {} does not exist", name),
        )
    })?;
    let params = parser::parse_routine_params(&routine.params_sql)?;
    if args.len() != params.len() {
        return Err(MysqlError::new(
            1318,
            "42000",
            format!(
                "Incorrect number of arguments for PROCEDURE {}; expected {}, got {}",
                name,
                params.len(),
                args.len()
            ),
        ));
    }
    let mut local_snapshot = locals.as_deref().cloned().unwrap_or_default();
    let mut arg_vals: Vec<Value> = Vec::with_capacity(params.len());
    let mut targets: Vec<Option<OutTarget>> = Vec::with_capacity(params.len());
    for (i, p) in params.iter().enumerate() {
        let expr = &args[i];
        let mode_out = p.mode.eq_ignore_ascii_case("OUT") || p.mode.eq_ignore_ascii_case("INOUT");
        let target = if mode_out {
            match expr {
                Expr::UserVar(u) => Some(OutTarget::User(u.clone())),
                Expr::Col(n)
                    if !n.contains('.')
                        && local_snapshot.contains_key(&n.to_ascii_lowercase()) =>
                {
                    Some(OutTarget::Local(n.to_ascii_lowercase()))
                }
                _ => None,
            }
        } else {
            None
        };
        if mode_out && target.is_none() {
            return Err(MysqlError::new(
                1414,
                "42000",
                format!(
                    "OUT or INOUT argument {} for routine {} is not a variable",
                    i + 1,
                    name
                ),
            ));
        }
        let val = if p.mode.eq_ignore_ascii_case("OUT") {
            Value::Null
        } else if let Some(t) = &target {
            match t {
                OutTarget::User(u) => session
                    .user_vars
                    .get(u)
                    .cloned()
                    .unwrap_or(Value::Null),
                OutTarget::Local(l) => local_snapshot.get(l).cloned().unwrap_or(Value::Null),
            }
        } else {
            let e2 = substitute_locals_expr(expr, &local_snapshot);
            eval_expr(access, &e2, &[], &[], session)?
        };
        let col = Column::new(&p.name, p.ty);
        arg_vals.push(coerce_value(val, &col)?);
        targets.push(target);
    }
    let (flow, final_vars) = run_routine_body(access, session, &routine, &params, arg_vals)?;
    for (i, p) in params.iter().enumerate() {
        if p.mode.eq_ignore_ascii_case("OUT") || p.mode.eq_ignore_ascii_case("INOUT") {
            if let Some(t) = &targets[i] {
                let v = final_vars
                    .get(&p.name.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or(Value::Null);
                match t {
                    OutTarget::User(u) => {
                        session.user_vars.insert(u.clone(), v);
                    }
                    OutTarget::Local(l) => {
                        local_snapshot.insert(l.clone(), v);
                    }
                }
            }
        }
    }
    if let Some(l) = locals {
        *l = local_snapshot;
    }
    match flow {
        Flow::Normal => Ok(()),
        Flow::Return(_) => Err(MysqlError::new(
            1320,
            "42000",
            "RETURN is only allowed in a FUNCTION",
        )),
        Flow::Leave(_) | Flow::Iterate(_) => Err(MysqlError::new(
            1243,
            "HY000",
            "Unsuitable routine control statement",
        )),
    }
}

pub(crate) fn run_routine_body(
    access: &mut dyn TableAccess,
    session: &mut Session,
    routine: &RoutineDef,
    params: &[RoutineParam],
    arg_vals: Vec<Value>,
) -> SqlResult<(Flow, HashMap<String, Value>)> {
    let stmts = parser::parse_routine_body(&routine.body_sql)?;
    let mut vars: HashMap<String, Value> = HashMap::new();
    let mut types: HashMap<String, DataType> = HashMap::new();
    for (p, v) in params.iter().zip(arg_vals) {
        let key = p.name.to_ascii_lowercase();
        vars.insert(key.clone(), v);
        types.insert(key, p.ty);
    }
    let is_function = routine.kind.eq_ignore_ascii_case("FUNCTION");
    let flow = exec_routine_stmts(
        access, session, &stmts, &mut vars, &mut types, is_function,
    )?;
    Ok((flow, vars))
}

pub(crate) fn exec_routine_stmts(
    access: &mut dyn TableAccess,
    session: &mut Session,
    stmts: &[Stmt],
    vars: &mut HashMap<String, Value>,
    types: &mut HashMap<String, DataType>,
    is_function: bool,
) -> SqlResult<Flow> {
    for stmt in stmts {
        match stmt {
            Stmt::Block { label, stmts } => {
                let flow = exec_routine_stmts(access, session, stmts, vars, types, is_function)?;
                match flow {
                    Flow::Normal => {}
                    Flow::Leave(l)
                        if label
                            .as_deref()
                            .map(|x| x.eq_ignore_ascii_case(&l))
                            .unwrap_or(false) => {}
                    other => return Ok(other),
                }
            }
            Stmt::Declare { vars: decls } => {
                for (name, ty, default) in decls {
                    let v = match default {
                        Some(e) => {
                            let e2 = substitute_locals_expr(e, vars);
                            let v = eval_expr(access, &e2, &[], &[], session)?;
                            coerce_value(v, &Column::new(name, *ty))?
                        }
                        None => Value::Null,
                    };
                    let key = name.to_ascii_lowercase();
                    vars.insert(key.clone(), v);
                    types.insert(key, *ty);
                }
            }
            Stmt::SetLocal { name, expr } => {
                let e2 = substitute_locals_expr(expr, vars);
                let v = eval_expr(access, &e2, &[], &[], session)?;
                let key = name.to_ascii_lowercase();
                let v = if let Some(ty) = types.get(&key) {
                    coerce_value(v, &Column::new(&key, *ty))?
                } else {
                    v
                };
                vars.insert(key, v);
            }
            Stmt::SetUserVar { name, expr } => {
                let e2 = substitute_locals_expr(expr, vars);
                let v = eval_expr(access, &e2, &[], &[], session)?;
                session.user_vars.insert(name.clone(), v);
            }
            Stmt::If {
                branches,
                else_branch,
            } => {
                let mut done = false;
                for (cond, body) in branches {
                    let c2 = substitute_locals_expr(cond, vars);
                    if eval_bool(access, &c2, &[], &[], session)? {
                        let flow = exec_routine_stmts(
                            access, session, body, &mut *vars, types, is_function,
                        )?;
                        if !matches!(flow, Flow::Normal) {
                            return Ok(flow);
                        }
                        done = true;
                        break;
                    }
                }
                if !done {
                    let flow = exec_routine_stmts(
                        access,
                        session,
                        else_branch,
                        &mut *vars,
                        types,
                        is_function,
                    )?;
                    if !matches!(flow, Flow::Normal) {
                        return Ok(flow);
                    }
                }
            }
            Stmt::While { label, cond, body } => {
                let loop_label = label.clone().map(|s| s.to_ascii_lowercase());
                let mut guard = 0usize;
                loop {
                    guard += 1;
                    if guard > 100_000 {
                        return Err(MysqlError::new(
                            3636,
                            "HY000",
                            "loop iteration limit exceeded",
                        ));
                    }
                    let c2 = substitute_locals_expr(cond, vars);
                    if !eval_bool(access, &c2, &[], &[], session)? {
                        break;
                    }
                    let flow = exec_routine_stmts(
                        access, session, body, &mut *vars, types, is_function,
                    )?;
                    match flow {
                        Flow::Normal => {}
                        Flow::Iterate(l)
                            if loop_label.as_deref() == Some(l.as_str()) =>
                        {
                            continue
                        }
                        Flow::Leave(l) if loop_label.as_deref() == Some(l.as_str()) => break,
                        other => return Ok(other),
                    }
                }
            }
            Stmt::Leave(l) => return Ok(Flow::Leave(l.to_ascii_lowercase())),
            Stmt::Iterate(l) => return Ok(Flow::Iterate(l.to_ascii_lowercase())),
            Stmt::Return(e) => {
                if !is_function {
                    return Err(MysqlError::new(
                        1320,
                        "42000",
                        "RETURN is only allowed in a FUNCTION",
                    ));
                }
                let e2 = substitute_locals_expr(e, vars);
                let v = eval_expr(access, &e2, &[], &[], session)?;
                return Ok(Flow::Return(v));
            }
            Stmt::Call { name, args } => {
                let out = exec_call_with_locals(access, session, name, args, Some(&mut *vars))?;
                match out {
                    Outcome::Rows { .. } => session.captured_results.push(out),
                    Outcome::Multi { results, error } => {
                        session.captured_results.extend(results);
                        if let Some(e) = error {
                            return Err(e);
                        }
                    }
                    Outcome::Ok { .. } => {}
                }
            }
            Stmt::Select(sel) if sel.into.is_some() => {
                let e2 = substitute_locals_stmt(stmt, vars)?;
                if let Stmt::Select(sel2) = e2 {
                    exec_select_into_values(
                        access,
                        session,
                        &sel2,
                        Some(&mut *vars),
                        Some(&*types),
                    )?;
                }
            }
            Stmt::SetNew { .. } => {
                return Err(MysqlError::new(
                    1362,
                    "HY000",
                    "SET NEW is only allowed in a BEFORE trigger",
                ))
            }
            Stmt::Signal {
                sqlstate,
                message,
                errno,
            } => {
                return Err(MysqlError::new(
                    errno.unwrap_or(1644),
                    yasql_core::types::static_sqlstate(sqlstate),
                    message.clone(),
                ));
            }
            other => {
                let e2 = substitute_locals_stmt(other, vars)?;
                let outcome = execute_with(access, session, &e2)?;
                match outcome {
                    Outcome::Rows { .. } => session.captured_results.push(outcome),
                    Outcome::Multi { results, error } => {
                        session.captured_results.extend(results);
                        if let Some(e) = error {
                            return Err(e);
                        }
                    }
                    Outcome::Ok { .. } => {}
                }
            }
        }
    }
    Ok(Flow::Normal)
}

pub(crate) fn call_user_function(
    access: &mut dyn TableAccess,
    session: &Session,
    routine: &RoutineDef,
    values: Vec<Value>,
) -> SqlResult<Value> {
    let params = parser::parse_routine_params(&routine.params_sql)?;
    if values.len() != params.len() {
        return Err(MysqlError::new(
            1318,
            "42000",
            format!(
                "Incorrect number of arguments for FUNCTION {}; expected {}, got {}",
                routine.name,
                params.len(),
                values.len()
            ),
        ));
    }
    let mut arg_vals = Vec::with_capacity(params.len());
    for (p, v) in params.iter().zip(values) {
        arg_vals.push(coerce_value(v, &Column::new(&p.name, p.ty))?);
    }
    let mut local = session.clone();
    local.txn = None;
    local.autocommit = true;
    let ret_ty = match &routine.returns_sql {
        Some(s) => Some(parser::parse_type_sql(s)?),
        None => None,
    };
    let (flow, _) = run_routine_body(access, &mut local, routine, &params, arg_vals)?;
    match flow {
        Flow::Return(v) => {
            if let Some(ty) = ret_ty {
                coerce_value(v, &Column::new("ret", ty))
            } else {
                Ok(v)
            }
        }
        Flow::Normal => Err(MysqlError::new(
            1320,
            "42000",
            format!("FUNCTION {} ended without RETURN", routine.name),
        )),
        Flow::Leave(_) | Flow::Iterate(_) => Err(MysqlError::new(
            1243,
            "HY000",
            "Unsuitable routine control statement",
        )),
    }
}
