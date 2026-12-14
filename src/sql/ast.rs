//! AST for the supported SQL subset.

use crate::types::{Column, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Lit(Value),
    Col(String),
    Bin(Box<Expr>, BinOp, Box<Expr>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    IsNull(Box<Expr>, bool),
    Like(Box<Expr>, Box<Expr>, bool),
    In(Box<Expr>, Vec<Expr>, bool),
    Between(Box<Expr>, Box<Expr>, Box<Expr>, bool),
    /// Built-in function or `@@variable`.
    Func(String, Vec<Expr>),
    /// `*` inside COUNT(*) or similar (unsupported elsewhere).
    Star,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Star,
    Col(String),
    Expr(Expr, Option<String>),
}

#[derive(Debug, Clone)]
pub struct SelectStmt {
    pub items: Vec<SelectItem>,
    pub table: Option<String>,
    pub filter: Option<Expr>,
    /// (column name or 1-based ordinal, ascending?)
    pub order: Vec<(String, bool)>,
    pub limit: Option<u64>,
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    CreateTable {
        name: String,
        if_not_exists: bool,
        columns: Vec<Column>,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    Truncate {
        name: String,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
    },
    Select(SelectStmt),
    Update {
        table: String,
        sets: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    ShowTables {
        like: Option<String>,
    },
    ShowDatabases,
    ShowWarnings,
    ShowVariables {
        like: Option<String>,
    },
    ShowCreateTable {
        name: String,
    },
    Describe {
        name: String,
    },
    Use {
        db: String,
    },
    /// Accepted and ignored: SET / BEGIN / COMMIT / ROLLBACK / FLUSH / ...
    Noop {
        kind: String,
    },
}
