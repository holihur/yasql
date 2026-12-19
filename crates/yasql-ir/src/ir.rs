//! IR scalar expressions and AST constant folding/validation helpers.

use yasql_core::types::{MysqlError, SqlResult, Value};
use yasql_sql::ast::{BinOp, Expr, JoinClause, SelectItem, SelectStmt, SetBranch, Cte, Stmt};

#[derive(Debug, Clone, PartialEq)]
pub enum IrExpr {
    Lit(Value),
    Col(String),
    Bin(BinOp, Box<IrExpr>, Box<IrExpr>),
    Not(Box<IrExpr>),
    Neg(Box<IrExpr>),
}

impl IrExpr {
    pub fn validate(&self) -> SqlResult<()> {
        match self {
            IrExpr::Lit(_) | IrExpr::Col(_) => Ok(()),
            IrExpr::Bin(_, a, b) => {
                a.validate()?;
                b.validate()
            }
            IrExpr::Not(a) | IrExpr::Neg(a) => a.validate(),
        }
    }

    /// Fold constant scalar operations in the IR expression tree.
    pub fn fold(self) -> SqlResult<IrExpr> {
        let folded = match self {
            IrExpr::Lit(v) => IrExpr::Lit(v),
            IrExpr::Col(c) => IrExpr::Col(c),
            IrExpr::Not(a) => {
                let a = a.fold()?;
                match a {
                    IrExpr::Lit(Value::Int(n)) => IrExpr::Lit(Value::Int(if n == 0 { 1 } else { 0 })),
                    other => IrExpr::Not(Box::new(other)),
                }
            }
            IrExpr::Neg(a) => {
                let a = a.fold()?;
                match a {
                    IrExpr::Lit(Value::Int(n)) => IrExpr::Lit(Value::Int(
                        n.checked_neg().ok_or_else(|| MysqlError::new(1690, "22003", "BIGINT value is out of range"))?,
                    )),
                    other => IrExpr::Neg(Box::new(other)),
                }
            }
            IrExpr::Bin(op, a, b) => {
                let a = a.fold()?;
                let b = b.fold()?;
                if let (IrExpr::Lit(Value::Int(x)), IrExpr::Lit(Value::Int(y))) = (&a, &b) {
                    let r = match op {
                        BinOp::Add => x.checked_add(*y),
                        BinOp::Sub => x.checked_sub(*y),
                        BinOp::Mul => x.checked_mul(*y),
                        BinOp::Div => if *y == 0 { None } else { x.checked_div(*y) },
                        BinOp::Mod => if *y == 0 { None } else { x.checked_rem(*y) },
                        BinOp::Eq => Some(if x == y { 1 } else { 0 }),
                        BinOp::Ne => Some(if x != y { 1 } else { 0 }),
                        BinOp::Lt => Some(if x < y { 1 } else { 0 }),
                        BinOp::Le => Some(if x <= y { 1 } else { 0 }),
                        BinOp::Gt => Some(if x > y { 1 } else { 0 }),
                        BinOp::Ge => Some(if x >= y { 1 } else { 0 }),
                        BinOp::And => Some(if *x != 0 && *y != 0 { 1 } else { 0 }),
                        BinOp::Or => Some(if *x != 0 || *y != 0 { 1 } else { 0 }),
                    };
                    if let Some(v) = r {
                        return Ok(IrExpr::Lit(Value::Int(v)));
                    }
                }
                IrExpr::Bin(op, Box::new(a), Box::new(b))
            }
        };
        Ok(folded)
    }
}

pub fn fold_expr(e: &Expr) -> Expr {
    match e {
        Expr::Bin(l, op, r) => {
            let l = fold_expr(l);
            let r = fold_expr(r);
            if let (Expr::Lit(Value::Int(a)), Expr::Lit(Value::Int(b))) = (&l, &r) {
                let v = match op {
                    BinOp::Add => a.checked_add(*b),
                    BinOp::Sub => a.checked_sub(*b),
                    BinOp::Mul => a.checked_mul(*b),
                    BinOp::Mod if *b != 0 => a.checked_rem(*b),
                    _ => None,
                };
                if let Some(v) = v {
                    return Expr::Lit(Value::Int(v));
                }
            }
            Expr::Bin(Box::new(l), *op, Box::new(r))
        }
        Expr::Neg(x) => {
            let x = fold_expr(x);
            if let Expr::Lit(Value::Int(n)) = &x {
                if let Some(v) = n.checked_neg() {
                    return Expr::Lit(Value::Int(v));
                }
            }
            Expr::Neg(Box::new(x))
        }
        Expr::Not(x) => Expr::Not(Box::new(fold_expr(x))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(fold_expr(x)), *n),
        Expr::Like(a, b, n) => Expr::Like(Box::new(fold_expr(a)), Box::new(fold_expr(b)), *n),
        Expr::In(a, list, n) => Expr::In(Box::new(fold_expr(a)), list.iter().map(fold_expr).collect(), *n),
        Expr::Between(a, lo, hi, n) => Expr::Between(Box::new(fold_expr(a)), Box::new(fold_expr(lo)), Box::new(fold_expr(hi)), *n),
        Expr::Func(name, args) => Expr::Func(name.clone(), args.iter().map(fold_expr).collect()),
        Expr::Case { operand, whens, default } => Expr::Case {
            operand: operand.as_ref().map(|x| Box::new(fold_expr(x))),
            whens: whens.iter().map(|(a, b)| (fold_expr(a), fold_expr(b))).collect(),
            default: default.as_ref().map(|x| Box::new(fold_expr(x))),
        },
        Expr::Cast(x, ty) => Expr::Cast(Box::new(fold_expr(x)), *ty),
        Expr::Row(items) => Expr::Row(items.iter().map(fold_expr).collect()),
        other => other.clone(),
    }
}

pub fn fold_select(sel: &SelectStmt) -> SelectStmt {
    let mut out = sel.clone();
    out.ctes = sel.ctes.iter().map(|c| Cte { name: c.name.clone(), columns: c.columns.clone(), query: fold_select(&c.query), recursive: c.recursive }).collect();
    out.set_ops = sel.set_ops.iter().map(|b| SetBranch { op: b.op, all: b.all, stmt: fold_select(&b.stmt) }).collect();
    out.left_branch = sel.left_branch.as_ref().map(|b| Box::new(fold_select(b)));
    out.items = sel.items.clone();
    out.derived = sel.derived.as_ref().map(|d| Box::new(fold_select(d)));
    out.joins = sel.joins.iter().map(|j| JoinClause { kind: j.kind, natural: j.natural, table: j.table.clone(), alias: j.alias.clone(), on: j.on.as_ref().map(fold_expr), using: j.using.clone(), derived: j.derived.as_ref().map(|d| Box::new(fold_select(d))) }).collect();
    out.filter = sel.filter.as_ref().map(fold_expr);
    out.group_by = sel.group_by.iter().map(fold_expr).collect();
    out.having = sel.having.as_ref().map(fold_expr);
    out
}

pub fn fold_stmt(stmt: &Stmt) -> Stmt {
    match stmt {
        Stmt::Select(s) => Stmt::Select(fold_select(s)),
        Stmt::Insert { table, columns, rows } => Stmt::Insert {
            table: table.clone(),
            columns: columns.clone(),
            rows: rows.iter().map(|r| r.iter().map(fold_expr).collect()).collect(),
        },
        Stmt::InsertSelect { table, columns, query } => Stmt::InsertSelect { table: table.clone(), columns: columns.clone(), query: Box::new(fold_select(query)) },
        Stmt::InsertOnDup { table, columns, rows, updates } => Stmt::InsertOnDup {
            table: table.clone(),
            columns: columns.clone(),
            rows: rows.iter().map(|r| r.iter().map(fold_expr).collect()).collect(),
            updates: updates.iter().map(|(c, e)| (c.clone(), fold_expr(e))).collect(),
        },
        Stmt::Update { table, sets, filter, order_by, limit } => Stmt::Update {
            table: table.clone(),
            sets: sets.iter().map(|(c, e)| (c.clone(), fold_expr(e))).collect(),
            filter: filter.as_ref().map(fold_expr),
            order_by: order_by.clone(),
            limit: *limit,
        },
        Stmt::UpdateJoin { table, alias, joins, sets, filter } => Stmt::UpdateJoin {
            table: table.clone(), alias: alias.clone(),
            joins: joins.iter().map(|j| JoinClause { kind: j.kind, natural: j.natural, table: j.table.clone(), alias: j.alias.clone(), on: j.on.as_ref().map(fold_expr), using: j.using.clone(), derived: j.derived.as_ref().map(|d| Box::new(fold_select(d))) }).collect(),
            sets: sets.iter().map(|(c, e)| (c.clone(), fold_expr(e))).collect(),
            filter: filter.as_ref().map(fold_expr),
        },
        Stmt::Delete { table, filter, order_by, limit } => Stmt::Delete { table: table.clone(), filter: filter.as_ref().map(fold_expr), order_by: order_by.clone(), limit: *limit },
        Stmt::DeleteJoin { targets, table, alias, joins, filter } => Stmt::DeleteJoin {
            targets: targets.clone(), table: table.clone(), alias: alias.clone(),
            joins: joins.iter().map(|j| JoinClause { kind: j.kind, natural: j.natural, table: j.table.clone(), alias: j.alias.clone(), on: j.on.as_ref().map(fold_expr), using: j.using.clone(), derived: j.derived.as_ref().map(|d| Box::new(fold_select(d))) }).collect(),
            filter: filter.as_ref().map(fold_expr),
        },
        Stmt::CreateTableAs { name, if_not_exists, query } => Stmt::CreateTableAs { name: name.clone(), if_not_exists: *if_not_exists, query: Box::new(fold_select(query)) },
        other => other.clone(),
    }
}

pub fn stmt_has_write(stmt: &Stmt) -> bool {
    !matches!(stmt, Stmt::Select(_) | Stmt::ShowTables { .. } | Stmt::ShowDatabases | Stmt::ShowVariables { .. } | Stmt::ShowStatus { .. } | Stmt::ShowWarnings | Stmt::ShowIndex { .. } | Stmt::ShowTableStatus { .. } | Stmt::ShowPlugins | Stmt::ShowRoutineStatus { .. } | Stmt::ShowCreateTable { .. } | Stmt::ShowCreateDatabase { .. } | Stmt::ShowCreateView { .. } | Stmt::Describe { .. } | Stmt::ShowGrants { .. } | Stmt::Noop { .. })
}


/// Lower a supported AST expression into the typed IR expression tree.
pub fn lower_expr(e: &Expr) -> Option<IrExpr> {
    match e {
        Expr::Lit(v) => Some(IrExpr::Lit(v.clone())),
        Expr::Col(c) => Some(IrExpr::Col(c.clone())),
        Expr::Bin(l, op, r) => Some(IrExpr::Bin(*op, Box::new(lower_expr(l)?), Box::new(lower_expr(r)?))),
        Expr::Not(x) => Some(IrExpr::Not(Box::new(lower_expr(x)?))),
        Expr::Neg(x) => Some(IrExpr::Neg(Box::new(lower_expr(x)?))),
        _ => None,
    }
}

fn validate_one(e: &Expr, lowered: &mut usize) -> SqlResult<()> {
    if let Some(ir) = lower_expr(e) {
        ir.validate()?;
        let _ = ir.fold()?;
        *lowered += 1;
    }
    match e {
        Expr::Bin(l, _, r) | Expr::Like(l, r, _) => {
            validate_one(l, lowered)?;
            validate_one(r, lowered)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => validate_one(x, lowered),
        Expr::In(x, list, _) => {
            validate_one(x, lowered)?;
            for item in list { validate_one(item, lowered)?; }
            Ok(())
        }
        Expr::Between(a, b, c, _) => {
            validate_one(a, lowered)?;
            validate_one(b, lowered)?;
            validate_one(c, lowered)
        }
        Expr::Func(_, args) | Expr::Row(args) => {
            for item in args { validate_one(item, lowered)?; }
            Ok(())
        }
        Expr::Case { operand, whens, default } => {
            if let Some(o) = operand { validate_one(o, lowered)?; }
            for (c, v) in whens { validate_one(c, lowered)?; validate_one(v, lowered)?; }
            if let Some(d) = default { validate_one(d, lowered)?; }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_select_exprs(sel: &SelectStmt, lowered: &mut usize) -> SqlResult<()> {
    for item in &sel.items {
        if let SelectItem::Expr(e, _) = item { validate_one(e, lowered)?; }
    }
    for join in &sel.joins {
        if let Some(on) = &join.on { validate_one(on, lowered)?; }
    }
    if let Some(f) = &sel.filter { validate_one(f, lowered)?; }
    for g in &sel.group_by { validate_one(g, lowered)?; }
    if let Some(h) = &sel.having { validate_one(h, lowered)?; }
    for cte in &sel.ctes { validate_select_exprs(&cte.query, lowered)?; }
    for branch in &sel.set_ops { validate_select_exprs(&branch.stmt, lowered)?; }
    if let Some(d) = &sel.derived { validate_select_exprs(d, lowered)?; }
    Ok(())
}

/// Lower/validate/fold all supported expressions in a statement. Returns how
/// many expressions were lowered into `IrExpr`.
pub fn validate_stmt_exprs(stmt: &Stmt) -> SqlResult<usize> {
    let mut lowered = 0usize;
    match stmt {
        Stmt::Select(s) => validate_select_exprs(s, &mut lowered)?,
        Stmt::Insert { rows, .. } => {
            for row in rows { for e in row { validate_one(e, &mut lowered)?; } }
        }
        Stmt::InsertOnDup { rows, updates, .. } => {
            for row in rows { for e in row { validate_one(e, &mut lowered)?; } }
            for (_, e) in updates { validate_one(e, &mut lowered)?; }
        }
        Stmt::InsertSelect { query, .. } | Stmt::CreateTableAs { query, .. } => validate_select_exprs(query, &mut lowered)?,
        Stmt::Update { sets, filter, .. } | Stmt::UpdateJoin { sets, filter, .. } => {
            for (_, e) in sets { validate_one(e, &mut lowered)?; }
            if let Some(f) = filter { validate_one(f, &mut lowered)?; }
        }
        Stmt::Delete { filter, .. } | Stmt::DeleteJoin { filter, .. } => {
            if let Some(f) = filter { validate_one(f, &mut lowered)?; }
        }
        _ => {}
    }
    Ok(lowered)
}


fn expr_has_foldable(e: &Expr) -> bool {
    match e {
        Expr::Bin(l, op, r) => matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Mod) || expr_has_foldable(l) || expr_has_foldable(r),
        Expr::Neg(x) | Expr::Not(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => expr_has_foldable(x),
        Expr::Like(a, b, _) => expr_has_foldable(a) || expr_has_foldable(b),
        Expr::In(a, list, _) => expr_has_foldable(a) || list.iter().any(expr_has_foldable),
        Expr::Between(a, b, c, _) => expr_has_foldable(a) || expr_has_foldable(b) || expr_has_foldable(c),
        Expr::Func(_, args) | Expr::Row(args) => args.iter().any(expr_has_foldable),
        Expr::Case { operand, whens, default } => operand.as_deref().map(expr_has_foldable).unwrap_or(false)
            || whens.iter().any(|(a, b)| expr_has_foldable(a) || expr_has_foldable(b))
            || default.as_deref().map(expr_has_foldable).unwrap_or(false),
        _ => false,
    }
}

fn select_has_foldable(sel: &SelectStmt) -> bool {
    sel.joins.iter().any(|j| j.on.as_ref().map(expr_has_foldable).unwrap_or(false))
        || sel.filter.as_ref().map(expr_has_foldable).unwrap_or(false)
        || sel.group_by.iter().any(expr_has_foldable)
        || sel.having.as_ref().map(expr_has_foldable).unwrap_or(false)
        || sel.ctes.iter().any(|c| select_has_foldable(&c.query))
        || sel.set_ops.iter().any(|b| select_has_foldable(&b.stmt))
        || sel.derived.as_ref().map(|d| select_has_foldable(d)).unwrap_or(false)
}

/// True when `fold_stmt` can change this statement (avoid cloning hot ASTs).
pub fn stmt_has_foldable(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Select(s) => select_has_foldable(s),
        Stmt::Insert { rows, .. } => rows.iter().any(|r| r.iter().any(expr_has_foldable)),
        Stmt::InsertOnDup { rows, updates, .. } => rows.iter().any(|r| r.iter().any(expr_has_foldable)) || updates.iter().any(|(_, e)| expr_has_foldable(e)),
        Stmt::InsertSelect { query, .. } | Stmt::CreateTableAs { query, .. } => select_has_foldable(query),
        Stmt::Update { sets, filter, .. } | Stmt::UpdateJoin { sets, filter, .. } => sets.iter().any(|(_, e)| expr_has_foldable(e)) || filter.as_ref().map(expr_has_foldable).unwrap_or(false),
        Stmt::Delete { filter, .. } | Stmt::DeleteJoin { filter, .. } => filter.as_ref().map(expr_has_foldable).unwrap_or(false),
        _ => false,
    }
}
