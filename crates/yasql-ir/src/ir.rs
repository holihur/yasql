//! IR scalar expressions and AST constant folding/validation helpers.

use yasql_core::types::{MysqlError, SqlResult, Value};
use crate::ast::{BinOp, Expr, JoinClause, SelectStmt, SetBranch, Cte, Stmt};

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
    out.joins = sel.joins.iter().map(|j| JoinClause { kind: j.kind, natural: j.natural, table: j.table.clone(), alias: j.alias.clone(), on: j.on.as_ref().map(fold_expr), using: j.using.clone() }).collect();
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
        Stmt::Update { table, sets, filter } => Stmt::Update {
            table: table.clone(),
            sets: sets.iter().map(|(c, e)| (c.clone(), fold_expr(e))).collect(),
            filter: filter.as_ref().map(fold_expr),
        },
        Stmt::UpdateJoin { table, alias, joins, sets, filter } => Stmt::UpdateJoin {
            table: table.clone(), alias: alias.clone(),
            joins: joins.iter().map(|j| JoinClause { kind: j.kind, natural: j.natural, table: j.table.clone(), alias: j.alias.clone(), on: j.on.as_ref().map(fold_expr), using: j.using.clone() }).collect(),
            sets: sets.iter().map(|(c, e)| (c.clone(), fold_expr(e))).collect(),
            filter: filter.as_ref().map(fold_expr),
        },
        Stmt::Delete { table, filter, order_by, limit } => Stmt::Delete { table: table.clone(), filter: filter.as_ref().map(fold_expr), order_by: order_by.clone(), limit: *limit },
        Stmt::DeleteJoin { targets, table, alias, joins, filter } => Stmt::DeleteJoin {
            targets: targets.clone(), table: table.clone(), alias: alias.clone(),
            joins: joins.iter().map(|j| JoinClause { kind: j.kind, natural: j.natural, table: j.table.clone(), alias: j.alias.clone(), on: j.on.as_ref().map(fold_expr), using: j.using.clone() }).collect(),
            filter: filter.as_ref().map(fold_expr),
        },
        Stmt::CreateTableAs { name, if_not_exists, query } => Stmt::CreateTableAs { name: name.clone(), if_not_exists: *if_not_exists, query: Box::new(fold_select(query)) },
        other => other.clone(),
    }
}

pub fn stmt_has_write(stmt: &Stmt) -> bool {
    !matches!(stmt, Stmt::Select(_) | Stmt::ShowTables { .. } | Stmt::ShowDatabases | Stmt::ShowVariables { .. } | Stmt::ShowStatus { .. } | Stmt::ShowWarnings | Stmt::ShowIndex { .. } | Stmt::ShowTableStatus { .. } | Stmt::ShowPlugins | Stmt::ShowRoutineStatus { .. } | Stmt::ShowCreateTable { .. } | Stmt::ShowCreateDatabase { .. } | Stmt::ShowCreateView { .. } | Stmt::Describe { .. } | Stmt::ShowGrants { .. } | Stmt::Noop { .. })
}
