//! AST for the supported SQL subset.

use yasql_core::types::{Column, ForeignKey, Value};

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
    Cast(Box<Expr>, yasql_core::types::DataType),
    /// Scalar subquery: `(SELECT ...)`
    Subquery(Box<SelectStmt>),
    /// `?` placeholder in a prepared statement.
    Param(u32),
    /// `@user_var` session variable.
    UserVar(String),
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
    /// Row value constructor `(a, b, ...)`.
    Row(Vec<Expr>),
    /// `DEFAULT` keyword in INSERT/UPDATE values.
    Default,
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
    StarOf(String),
    Col(String),
    Expr(Expr, Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
    pub kind: JoinKind,
    pub natural: bool,
    pub table: String,
    pub alias: Option<String>,
    pub on: Option<Expr>,
    pub using: Option<Vec<String>>,
    pub derived: Option<Box<SelectStmt>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoutineParam {
    pub mode: String,
    pub name: String,
    pub ty: yasql_core::types::DataType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectLock {
    Update,
    Share,
}

pub type IndexColumnSpec = (String, Option<u32>);
pub type IndexSpecList = Vec<IndexColumnSpec>;
pub const FUNCTIONAL_INDEX_MARKER: &str = "\u{0}yasql_functional_index";

pub type InlineIndexDef = (String, IndexSpecList, bool);

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
    /// `WITH ...` CTE definitions attached to this query.
    pub ctes: Vec<Cte>,
    /// Additional compound-query branches applied left-to-right on this query.
    pub set_ops: Vec<SetBranch>,
    /// When a compound query's left operand is itself a parenthesized
    /// compound query (or carries its own ORDER BY/LIMIT), it is stored here
    /// so the wrapper's core fields can be empty.
    pub left_branch: Option<Box<SelectStmt>>,
    pub items: Vec<SelectItem>,
    pub distinct: bool,
    /// `SQL_CALC_FOUND_ROWS`: remember the pre-LIMIT row count for FOUND_ROWS().
    pub calc_found_rows: bool,
    pub table: Option<String>,
    /// `FROM (SELECT ...) alias` derived table.
    pub derived: Option<Box<SelectStmt>>,
    /// `VALUES ROW(...), ...` row constructor source.
    pub values: Option<Vec<Vec<Expr>>>,
    /// Alias for the base table (`FROM t AS x`).
    pub table_alias: Option<String>,
    /// Optional alias column list (`FROM (sub) t(a,b)`).
    pub table_alias_cols: Vec<String>,
    /// INNER / LEFT JOIN clauses, in order.
    pub joins: Vec<JoinClause>,
    pub filter: Option<Expr>,
    /// (column name or 1-based ordinal, ascending?)
    pub order: Vec<(String, bool)>,
    pub limit: Option<u64>,
    pub offset: u64,
    /// Unbound parameter index for `LIMIT ?` / `OFFSET ?` (resolved by bind).
    pub limit_param: Option<u32>,
    pub offset_param: Option<u32>,
    /// `GROUP BY` expressions (empty when absent).
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    /// `SELECT ... INTO target, ...` (user variables or routine locals).
    pub into: Option<Vec<String>>,
    /// `FOR UPDATE` / `FOR SHARE` row locking clause.
    pub lock: Option<SelectLock>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterColumnOp {
    Add(Column),
    Drop(String),
    RenameColumn { old: String, new: String },
    RenameIndex { old: String, new: String },
    RenameTable(String),
    DropConstraint(String),
    Modify(Column),
    Change {
        old: String,
        new: Column,
    },
    AddIndex {
        name: String,
        cols: Vec<(String, Option<u32>)>,
        unique: bool,
    },
    DropIndex(String),
    AddPrimary(Vec<(String, Option<u32>)>),
    DropPrimary,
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
        /// Inline plain KEY/INDEX definitions: (name, column specs).
        indexes: Vec<InlineIndexDef>,
        foreign_keys: Vec<ForeignKey>,
        comment: String,
        charset: Option<String>,
        collation: Option<String>,
    },
    CreateTableLike {
        name: String,
        if_not_exists: bool,
        like: String,
    },
    CreateTableAs {
        name: String,
        if_not_exists: bool,
        query: Box<SelectStmt>,
    },
    AlterTable {
        table: String,
        add_foreign_keys: Vec<ForeignKey>,
        drop_foreign_keys: Vec<String>,
        column_ops: Vec<AlterColumnOp>,
        comment: Option<String>,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        prefixes: Vec<Option<u32>>,
        unique: bool,
    },
    DropIndex {
        name: String,
        table: String,
    },
    CreateDatabase {
        name: String,
        if_not_exists: bool,
        charset: Option<String>,
        collation: Option<String>,
    },
    DropDatabase {
        name: String,
        if_exists: bool,
    },
    CreateUser {
        name: String,
        host: String,
        password: String,
        if_not_exists: bool,
    },
    DropUser {
        users: Vec<(String, String)>,
        if_exists: bool,
    },
    Grant {
        privileges: Vec<String>,
        db: Option<String>,
        table: Option<String>,
        user: String,
        host: String,
        grant_option: bool,
        identified_by: Option<String>,
    },
    Revoke {
        privileges: Vec<String>,
        db: Option<String>,
        table: Option<String>,
        user: String,
        host: String,
    },
    ShowGrants {
        user: Option<String>,
        host: Option<String>,
    },
    SetIsolation {
        global: bool,
        level: String,
    },
    SetTransaction {
        global: bool,
        session: bool,
        level: Option<String>,
        read_only: Option<bool>,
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
    InsertSelect {
        table: String,
        columns: Option<Vec<String>>,
        query: Box<SelectStmt>,
    },
    InsertOnDup {
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
        updates: Vec<(String, Expr)>,
    },
    Select(SelectStmt),
    Update {
        table: String,
        sets: Vec<(String, Expr)>,
        filter: Option<Expr>,
        order_by: Vec<(String, bool)>,
        limit: Option<u64>,
    },
    UpdateJoin {
        table: String,
        alias: Option<String>,
        joins: Vec<JoinClause>,
        sets: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
        order_by: Vec<(String, bool)>,
        limit: Option<u64>,
    },
    DeleteJoin {
        targets: Vec<String>,
        table: String,
        alias: Option<String>,
        joins: Vec<JoinClause>,
        filter: Option<Expr>,
    },
    /// ANALYZE / CHECK / OPTIMIZE / REPAIR TABLE (metadata-only ops).
    TableMaintenance {
        op: String,
        tables: Vec<String>,
    },
    ShowTables {
        db: Option<String>,
        like: Option<String>,
        /// `SHOW FULL TABLES`: also return the table type column.
        full: bool,
        filter: Option<Expr>,
    },
    ShowDatabases,
    ShowCreateDatabase {
        name: String,
    },
    ShowTableStatus {
        db: Option<String>,
        like: Option<String>,
        filter: Option<Expr>,
    },
    ShowPlugins,
    ShowRoutineStatus {
        kind: String,
        like: Option<String>,
        filter: Option<Expr>,
    },
    ShowWarnings,
    ShowVariables {
        like: Option<String>,
        filter: Option<Expr>,
    },
    ShowCreateTable {
        name: String,
    },
    ShowIndex {
        name: String,
        db: Option<String>,
        filter: Option<Expr>,
    },
    ShowStatus {
        like: Option<String>,
        filter: Option<Expr>,
    },
    ShowCharacterSet {
        like: Option<String>,
        filter: Option<Expr>,
    },
    ShowCollation {
        like: Option<String>,
        filter: Option<Expr>,
    },
    Describe {
        name: String,
        full: bool,
        db: Option<String>,
        like: Option<String>,
        filter: Option<Expr>,
    },
    Use {
        db: String,
    },
    /// `BEGIN` / `START TRANSACTION` (implicitly commits an open txn).
    Begin { read_only: bool },
    /// `SET autocommit = {0|1|ON|OFF}` — disables/restores per-statement commit.
    SetAutocommit(bool),
    Commit,
    Rollback,
    SavePoint(String),
    RollbackToSavePoint(String),
    ReleaseSavePoint(String),
    /// DDL / objects / routines
    CreateView {
        name: String,
        or_replace: bool,
        columns: Vec<String>,
        query: SelectStmt,
        query_sql: String,
    },
    DropView {
        names: Vec<String>,
        if_exists: bool,
    },
    ShowCreateView {
        name: String,
    },
    CreateTrigger {
        name: String,
        table: String,
        timing: String,
        event: String,
        body_sql: String,
    },
    DropTrigger {
        name: String,
        if_exists: bool,
    },
    CreateRoutine {
        name: String,
        kind: String,
        params_sql: String,
        returns_sql: Option<String>,
        body_sql: String,
    },
    DropRoutine {
        name: String,
        kind: String,
        if_exists: bool,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
    LoadData {
        infile: String,
        table: String,
        fields_terminated: String,
        lines_terminated: String,
        ignore_lines: usize,
    },
    Signal {
        sqlstate: String,
        message: String,
        errno: Option<u16>,
    },
    PrepareSql {
        name: String,
        source: Expr,
    },
    ExecuteSql {
        name: String,
        using: Vec<Expr>,
    },
    DeallocatePrepare {
        name: String,
    },
    SetNew {
        column: String,
        expr: Expr,
    },
    SetUserVar {
        name: String,
        expr: Expr,
    },
    SetSystemVar {
        name: String,
        value: Expr,
    },
    SetMultiple {
        items: Vec<(String, Expr)>,
    },
    SetNames {
        charset: String,
        collation: Option<String>,
    },
    SetCharacterSet {
        charset: String,
    },
    SetLocal {
        name: String,
        expr: Expr,
    },
    Block {
        label: Option<String>,
        stmts: Vec<Stmt>,
    },
    Declare {
        vars: Vec<(String, yasql_core::types::DataType, Option<Expr>)>,
    },
    If {
        branches: Vec<(Expr, Vec<Stmt>)>,
        else_branch: Vec<Stmt>,
    },
    While {
        label: Option<String>,
        cond: Expr,
        body: Vec<Stmt>,
    },
    Leave(String),
    Iterate(String),
    Return(Expr),
    /// Accepted and ignored: SET / FLUSH / LOCK / ...
    Noop {
        kind: String,
    },
}
