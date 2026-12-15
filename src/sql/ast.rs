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
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        default: Option<Box<Expr>>,
    },
    /// `CAST(expr AS type)` / `CONVERT(expr, type)`
    Cast(Box<Expr>, crate::types::DataType),
    /// Scalar subquery: `(SELECT ...)`
    Subquery(Box<SelectStmt>),
    /// `?` placeholder in a prepared statement.
    Param(u32),
    /// `expr [NOT] IN (SELECT ...)`
    InSubquery {
        lhs: Box<Expr>,
        sub: Box<SelectStmt>,
        negated: bool,
    },
    /// Window function call: `<func>(args) OVER (PARTITION BY ... ORDER BY ... frame)`.
    Window {
        func: Box<Expr>,
        partition_by: Vec<Expr>,
        order_by: Vec<(Expr, bool)>,
        frame: Option<WindowFrame>,
    },
    /// `*` inside COUNT(*) or similar (unsupported elsewhere).
    Star,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetBranch {
    pub op: SetOpKind,
    pub all: bool,
    pub stmt: SelectStmt,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    pub query: SelectStmt,
    pub recursive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowUnits {
    Rows,
    Range,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(i64),
    CurrentRow,
    Following(i64),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    pub units: WindowUnits,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Star,
    Col(String),
    Expr(Expr, Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
    pub kind: JoinKind,
    pub table: String,
    pub alias: Option<String>,
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
    /// `WITH ...` CTE definitions attached to this query.
    pub ctes: Vec<Cte>,
    /// Additional compound-query branches applied left-to-right on this query.
    pub set_ops: Vec<SetBranch>,
    pub items: Vec<SelectItem>,
    pub distinct: bool,
    pub table: Option<String>,
    /// Alias for the base table (`FROM t AS x`).
    pub table_alias: Option<String>,
    /// INNER / LEFT JOIN clauses, in order.
    pub joins: Vec<JoinClause>,
    pub filter: Option<Expr>,
    /// (column name or 1-based ordinal, ascending?)
    pub order: Vec<(String, bool)>,
    pub limit: Option<u64>,
    pub offset: u64,
    /// `GROUP BY` expressions (empty when absent).
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum Stmt {
    CreateTable {
        name: String,
        if_not_exists: bool,
        columns: Vec<Column>,
        /// Table-level unique constraints, by column name.
        uniques: Vec<Vec<String>>,
    },
    DropTable {
        names: Vec<String>,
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
    /// ANALYZE / CHECK / OPTIMIZE / REPAIR TABLE (metadata-only ops).
    TableMaintenance {
        op: String,
        tables: Vec<String>,
    },
    ShowTables {
        like: Option<String>,
        /// `SHOW FULL TABLES`: also return the table type column.
        full: bool,
    },
    ShowDatabases,
    ShowWarnings,
    ShowVariables {
        like: Option<String>,
    },
    ShowCreateTable {
        name: String,
    },
    ShowIndex {
        name: String,
    },
    ShowStatus {
        like: Option<String>,
    },
    Describe {
        name: String,
    },
    Use {
        db: String,
    },
    /// `BEGIN` / `START TRANSACTION` (implicitly commits an open txn).
    Begin,
    /// `SET autocommit = {0|1|ON|OFF}` — disables/restores per-statement commit.
    SetAutocommit(bool),
    Commit,
    Rollback,
    /// Accepted and ignored: SET / FLUSH / LOCK / ...
    Noop {
        kind: String,
    },
}
