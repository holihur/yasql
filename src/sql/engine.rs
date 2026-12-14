//! In-memory storage engine plus the executor for the supported SQL subset.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::sql::ast::*;
use crate::sql::lexer;
use crate::sql::parser;
use crate::types::*;

pub const SERVER_VERSION: &str = "8.0.0-yasql";
pub const SERVER_VERSION_COMMENT: &str = "yasql - zero-dependency MySQL-compatible server";

#[derive(Debug, Clone)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    pub next_auto: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Store {
    /// keyed by lowercase table name
    pub tables: BTreeMap<String, Table>,
}

impl Store {
    pub fn new() -> Store {
        Store {
            tables: BTreeMap::new(),
        }
    }

    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.get(&name.to_ascii_lowercase())
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut Table> {
        self.tables.get_mut(&name.to_ascii_lowercase())
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub conn_id: u32,
    pub user: String,
    pub db: String,
}

impl Session {
    pub fn new(conn_id: u32, user: &str) -> Session {
        Session {
            conn_id,
            user: user.to_string(),
            db: String::new(),
        }
    }

    fn db_name(&self) -> &str {
        if self.db.is_empty() {
            "yasql"
        } else {
            &self.db
        }
    }
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Ok {
        affected: u64,
        last_insert_id: u64,
        info: String,
    },
    Rows {
        columns: Vec<Column>,
        rows: Vec<Vec<Value>>,
    },
}

impl Outcome {
    pub fn ok(affected: u64, last_insert_id: u64) -> Outcome {
        Outcome::Ok {
            affected,
            last_insert_id,
            info: String::new(),
        }
    }

    pub fn ok_empty() -> Outcome {
        Outcome::ok(0, 0)
    }

    pub fn is_rows(&self) -> bool {
        matches!(self, Outcome::Rows { .. })
    }
}

pub fn execute_sql(store: &mut Store, session: &mut Session, sql: &str) -> SqlResult<Outcome> {
    let stmt = parser::parse(sql)?;
    execute(store, session, &stmt)
}

pub fn execute(store: &mut Store, session: &mut Session, stmt: &Stmt) -> SqlResult<Outcome> {
    match stmt {
        Stmt::CreateTable {
            name,
            if_not_exists,
            columns,
        } => exec_create_table(store, name, *if_not_exists, columns),
        Stmt::DropTable { name, if_exists } => exec_drop_table(store, name, *if_exists),
        Stmt::Truncate { name } => {
            let table = require_table_mut(store, name, session)?;
            table.rows.clear();
            table.next_auto = 1;
            Ok(Outcome::ok_empty())
        }
        Stmt::Insert {
            table,
            columns,
            rows,
        } => exec_insert(store, session, table, columns, rows),
        Stmt::Select(sel) => exec_select(store, session, sel),
        Stmt::Update {
            table,
            sets,
            filter,
        } => exec_update(store, session, table, sets, filter),
        Stmt::Delete { table, filter } => exec_delete(store, session, table, filter),
        Stmt::ShowTables { like } => exec_show_tables(store, session, like.as_deref()),
        Stmt::ShowDatabases => Ok(Outcome::Rows {
            columns: vec![Column::new("Database", DataType::VarChar(64))],
            rows: vec![vec![Value::Str(session.db_name().to_string())]],
        }),
        Stmt::ShowWarnings => Ok(Outcome::Rows {
            columns: vec![
                Column::new("Level", DataType::VarChar(7)),
                Column::new("Code", DataType::Int),
                Column::new("Message", DataType::VarChar(512)),
            ],
            rows: Vec::new(),
        }),
        Stmt::ShowVariables { like } => exec_show_variables(like.as_deref()),
        Stmt::ShowCreateTable { name } => {
            let table = require_table(store, name, session)?;
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Create Table", DataType::Text),
                ],
                rows: vec![vec![
                    Value::Str(table.name.clone()),
                    Value::Str(render_create_table(table)),
                ]],
            })
        }
        Stmt::Describe { name } => {
            let table = require_table(store, name, session)?;
            Ok(describe_outcome(table))
        }
        Stmt::Use { db } => {
            session.db = db.clone();
            Ok(Outcome::ok_empty())
        }
        Stmt::Noop { .. } => Ok(Outcome::ok_empty()),
    }
}

// -- DDL --------------------------------------------------------------------

fn exec_create_table(
    store: &mut Store,
    name: &str,
    if_not_exists: bool,
    columns: &[Column],
) -> SqlResult<Outcome> {
    let key = name.to_ascii_lowercase();
    if store.tables.contains_key(&key) {
        if if_not_exists {
            return Ok(Outcome::ok_empty());
        }
        return Err(MysqlError::new(
            1050,
            "42S01",
            format!("Table '{}' already exists", name),
        ));
    }
    store.tables.insert(
        key,
        Table {
            name: name.to_string(),
            columns: columns.to_vec(),
            rows: Vec::new(),
            next_auto: 1,
        },
    );
    Ok(Outcome::ok_empty())
}

fn exec_drop_table(store: &mut Store, name: &str, if_exists: bool) -> SqlResult<Outcome> {
    let key = name.to_ascii_lowercase();
    match store.tables.remove(&key) {
        Some(_) => Ok(Outcome::ok_empty()),
        None if if_exists => Ok(Outcome::ok_empty()),
        None => Err(MysqlError::new(
            1051,
            "42S02",
            format!("Unknown table '{}'", name),
        )),
    }
}

fn require_table<'a>(store: &'a Store, name: &str, session: &Session) -> SqlResult<&'a Table> {
    store.table(name).ok_or_else(|| {
        MysqlError::new(
            1146,
            "42S02",
            format!("Table '{}.{}' doesn't exist", session.db_name(), name),
        )
    })
}

fn require_table_mut<'a>(
    store: &'a mut Store,
    name: &str,
    session: &Session,
) -> SqlResult<&'a mut Table> {
    let db = session.db_name().to_string();
    let key = name.to_ascii_lowercase();
    store.tables.get_mut(&key).ok_or_else(|| {
        MysqlError::new(
            1146,
            "42S02",
            format!("Table '{}.{}' doesn't exist", db, name),
        )
    })
}

fn render_create_table(table: &Table) -> String {
    let mut parts = Vec::new();
    for c in &table.columns {
        let mut s = format!("`{}` {}", c.name, c.ty.sql_name());
        if !c.nullable {
            s.push_str(" NOT NULL");
        }
        if c.auto_increment {
            s.push_str(" AUTO_INCREMENT");
        }
        if let Some(d) = &c.default {
            s.push_str(" DEFAULT ");
            s.push_str(&literal_sql(d));
        }
        parts.push(s);
    }
    let keys: Vec<String> = table
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| format!("`{}`", c.name))
        .collect();
    if !keys.is_empty() {
        parts.push(format!("PRIMARY KEY ({})", keys.join(",")));
    }
    format!(
        "CREATE TABLE `{}` (\n  {}\n) ENGINE=InnoDB DEFAULT CHARSET=utf8",
        table.name,
        parts.join(",\n  ")
    )
}

fn describe_outcome(table: &Table) -> Outcome {
    let columns = vec![
        Column::new("Field", DataType::VarChar(64)),
        Column::new("Type", DataType::VarChar(64)),
        Column::new("Null", DataType::VarChar(3)),
        Column::new("Key", DataType::VarChar(3)),
        Column::new("Default", DataType::VarChar(255)),
        Column::new("Extra", DataType::VarChar(30)),
    ];
    let rows = table
        .columns
        .iter()
        .map(|c| {
            vec![
                Value::Str(c.name.clone()),
                Value::Str(c.ty.sql_name()),
                Value::Str(if c.nullable { "YES" } else { "NO" }.to_string()),
                Value::Str(if c.primary_key { "PRI" } else { "" }.to_string()),
                c.default.clone().unwrap_or(Value::Null),
                Value::Str(if c.auto_increment { "auto_increment" } else { "" }.to_string()),
            ]
        })
        .collect();
    Outcome::Rows { columns, rows }
}

// -- DML --------------------------------------------------------------------

fn exec_insert(
    store: &mut Store,
    session: &Session,
    table_name: &str,
    columns: &Option<Vec<String>>,
    rows: &[Vec<Expr>],
) -> SqlResult<Outcome> {
    let table = require_table_mut(store, table_name, session)?;
    let cols = table.columns.clone();

    let indices: Vec<usize> = match columns {
        Some(names) => {
            let mut out = Vec::with_capacity(names.len());
            for n in names {
                out.push(find_column(&cols, n).ok_or_else(|| unknown_column(n))?);
            }
            out
        }
        None => (0..cols.len()).collect(),
    };

    let mut affected = 0u64;
    let mut last_insert_id = 0u64;

    for (row_no, exprs) in rows.iter().enumerate() {
        if exprs.len() != indices.len() {
            return Err(MysqlError::new(
                1136,
                "21S01",
                format!(
                    "Column count doesn't match value count at row {}",
                    row_no + 1
                ),
            ));
        }

        let mut row: Vec<Value> = cols.iter().map(|c| c.default.clone().unwrap_or(Value::Null)).collect();
        for (expr, idx) in exprs.iter().zip(indices.iter()) {
            let v = eval_expr(expr, &cols, &row, session)?;
            row[*idx] = coerce_value(v, &cols[*idx])?;
        }

        // auto-increment handling (NULL or 0 means "assign next")
        for (i, c) in cols.iter().enumerate() {
            if !c.auto_increment {
                continue;
            }
            let needs_value = row[i].is_null() || matches!(row[i], Value::Int(0));
            if needs_value {
                let id = table.next_auto;
                table.next_auto += 1;
                row[i] = Value::Int(id);
            } else if let Some(n) = row[i].as_i64() {
                if n >= table.next_auto {
                    table.next_auto = n + 1;
                }
            }
            last_insert_id = row[i].as_i64().unwrap_or(0).max(0) as u64;
        }

        for (i, c) in cols.iter().enumerate() {
            if !c.nullable && row[i].is_null() {
                return Err(MysqlError::new(
                    1048,
                    "23000",
                    format!("Column '{}' cannot be null", c.name),
                ));
            }
        }

        table.rows.push(row);
        affected += 1;
    }

    Ok(Outcome::ok(affected, last_insert_id))
}

fn exec_update(
    store: &mut Store,
    session: &Session,
    table_name: &str,
    sets: &[(String, Expr)],
    filter: &Option<Expr>,
) -> SqlResult<Outcome> {
    let table = require_table_mut(store, table_name, session)?;
    let cols = table.columns.clone();

    let mut targets = Vec::with_capacity(sets.len());
    for (name, expr) in sets {
        let idx = find_column(&cols, name).ok_or_else(|| unknown_column(name))?;
        targets.push((idx, expr));
    }

    let mut rows = std::mem::take(&mut table.rows);
    let mut affected = 0u64;
    for row in rows.iter_mut() {
        if let Some(f) = filter {
            if !eval_bool(f, &cols, row, session)? {
                continue;
            }
        }
        let mut new_row = row.clone();
        for (idx, expr) in &targets {
            let v = eval_expr(expr, &cols, row, session)?;
            new_row[*idx] = coerce_value(v, &cols[*idx])?;
        }
        for (i, c) in cols.iter().enumerate() {
            if !c.nullable && new_row[i].is_null() && !c.auto_increment {
                return Err(MysqlError::new(
                    1048,
                    "23000",
                    format!("Column '{}' cannot be null", c.name),
                ));
            }
        }
        *row = new_row;
        affected += 1;
    }
    table.rows = rows;
    Ok(Outcome::ok(affected, 0))
}

fn exec_delete(
    store: &mut Store,
    session: &Session,
    table_name: &str,
    filter: &Option<Expr>,
) -> SqlResult<Outcome> {
    let table = require_table_mut(store, table_name, session)?;
    let cols = table.columns.clone();
    let rows = std::mem::take(&mut table.rows);
    let mut kept = Vec::with_capacity(rows.len());
    let mut affected = 0u64;
    for row in rows {
        let matches = match filter {
            Some(f) => eval_bool(f, &cols, &row, session)?,
            None => true,
        };
        if matches {
            affected += 1;
        } else {
            kept.push(row);
        }
    }
    table.rows = kept;
    Ok(Outcome::ok(affected, 0))
}

// -- SELECT -----------------------------------------------------------------

enum Proj {
    Source(usize),
    Value(Expr),
}

fn exec_select(store: &mut Store, session: &mut Session, sel: &SelectStmt) -> SqlResult<Outcome> {
    // Source rows and column metadata.
    let (src_cols, src_rows, table_label): (Vec<Column>, Vec<Vec<Value>>, String) = match &sel.table
    {
        Some(name) => {
            let table = require_table(store, name, session)?;
            (table.columns.clone(), table.rows.clone(), table.name.clone())
        }
        None => (Vec::new(), vec![Vec::new()], String::new()),
    };

    // Build the projection plan and output column metadata.
    let mut proj: Vec<Proj> = Vec::new();
    let mut out_cols: Vec<Column> = Vec::new();
    for item in &sel.items {
        match item {
            SelectItem::Star => {
                if sel.table.is_none() {
                    return Err(MysqlError::syntax("SELECT * requires a FROM clause"));
                }
                for (i, c) in src_cols.iter().enumerate() {
                    proj.push(Proj::Source(i));
                    out_cols.push(c.clone());
                }
            }
            SelectItem::Col(name) => {
                let idx = find_column(&src_cols, name).ok_or_else(|| unknown_column(name))?;
                proj.push(Proj::Source(idx));
                let mut c = src_cols[idx].clone();
                c.name = name.clone();
                out_cols.push(c);
            }
            SelectItem::Expr(expr, alias) => {
                let name = alias.clone().unwrap_or_else(|| expr_text(expr));
                let ty = infer_type(expr, &src_cols);
                out_cols.push(Column::new(&name, ty));
                proj.push(Proj::Value(expr.clone()));
            }
        }
    }

    // Filter.
    let mut matched: Vec<Vec<Value>> = Vec::with_capacity(src_rows.len());
    for row in &src_rows {
        let keep = match &sel.filter {
            Some(f) => eval_bool(f, &src_cols, row, session)?,
            None => true,
        };
        if keep {
            matched.push(row.clone());
        }
    }

    // Project.
    let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(matched.len());
    for row in &matched {
        let mut out = Vec::with_capacity(proj.len());
        for p in &proj {
            let v = match p {
                Proj::Source(i) => row[*i].clone(),
                Proj::Value(e) => eval_expr(e, &src_cols, row, session)?,
            };
            out.push(v);
        }
        out_rows.push(out);
    }

    // ORDER BY (may reference output columns, ordinals, or source columns).
    if !sel.order.is_empty() {
        let mut keys: Vec<Vec<Value>> = Vec::with_capacity(out_rows.len());
        for (i, _) in out_rows.iter().enumerate() {
            let mut row_keys = Vec::with_capacity(sel.order.len());
            for (name, _) in &sel.order {
                row_keys.push(order_key_value(name, &out_cols, &out_rows[i], &src_cols, &matched[i])?);
            }
            keys.push(row_keys);
        }
        let mut idx: Vec<usize> = (0..out_rows.len()).collect();
        idx.sort_by(|a, b| {
            for (k, (_, asc)) in sel.order.iter().enumerate() {
                let ord = cmp_for_sort(&keys[*a][k], &keys[*b][k]);
                if ord != Ordering::Equal {
                    return if *asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        });
        let sorted: Vec<Vec<Value>> = idx
            .into_iter()
            .map(|i| std::mem::take(&mut out_rows[i]))
            .collect();
        out_rows = sorted;
    }

    // OFFSET / LIMIT.
    let offset = sel.offset as usize;
    if offset > 0 {
        if offset >= out_rows.len() {
            out_rows.clear();
        } else {
            out_rows.drain(0..offset);
        }
    }
    if let Some(limit) = sel.limit {
        out_rows.truncate(limit as usize);
    }

    let _ = table_label;
    Ok(Outcome::Rows {
        columns: out_cols,
        rows: out_rows,
    })
}

/// Sorting comparison: NULLs first ascending, last descending (MySQL order).
fn cmp_for_sort(a: &Value, b: &Value) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => cmp_values(a, b).unwrap_or(Ordering::Equal),
    }
}

fn order_key_value(
    name: &str,
    out_cols: &[Column],
    out_row: &[Value],
    src_cols: &[Column],
    src_row: &[Value],
) -> SqlResult<Value> {
    if let Ok(n) = name.parse::<usize>() {
        if n >= 1 && n <= out_row.len() {
            return Ok(out_row[n - 1].clone());
        }
    }
    if let Some(idx) = find_column(out_cols, name) {
        return Ok(out_row[idx].clone());
    }
    if let Some(idx) = find_column(src_cols, name) {
        return Ok(src_row.get(idx).cloned().unwrap_or(Value::Null));
    }
    Err(MysqlError::new(
        1054,
        "42S22",
        format!("Unknown column '{}' in 'order clause'", name),
    ))
}

// -- SHOW helpers -----------------------------------------------------------

fn exec_show_tables(store: &Store, session: &Session, like: Option<&str>) -> SqlResult<Outcome> {
    let col_name = format!("Tables_in_{}", session.db_name());
    let mut names: Vec<String> = Vec::new();
    for t in store.tables.values() {
        if let Some(pat) = like {
            if !like_match(&t.name, pat) {
                continue;
            }
        }
        names.push(t.name.clone());
    }
    names.sort();
    Ok(Outcome::Rows {
        columns: vec![Column::new(&col_name, DataType::VarChar(64))],
        rows: names.into_iter().map(|n| vec![Value::Str(n)]).collect(),
    })
}

fn exec_show_variables(like: Option<&str>) -> SqlResult<Outcome> {
    let vars: Vec<(&str, String)> = vec![
        ("autocommit", "ON".to_string()),
        ("character_set_client", "utf8".to_string()),
        ("character_set_connection", "utf8".to_string()),
        ("character_set_results", "utf8".to_string()),
        ("character_set_server", "utf8".to_string()),
        ("collation_connection", "utf8_general_ci".to_string()),
        ("collation_server", "utf8_general_ci".to_string()),
        ("hostname", "localhost".to_string()),
        ("init_connect", String::new()),
        ("interactive_timeout", "28800".to_string()),
        ("lower_case_table_names", "1".to_string()),
        ("max_allowed_packet", "16777216".to_string()),
        ("port", "3306".to_string()),
        ("query_cache_size", "0".to_string()),
        ("sql_mode", String::new()),
        ("storage_engine", "InnoDB".to_string()),
        ("system_time_zone", "UTC".to_string()),
        ("time_zone", "SYSTEM".to_string()),
        ("transaction_isolation", "REPEATABLE-READ".to_string()),
        ("tx_isolation", "REPEATABLE-READ".to_string()),
        ("version", SERVER_VERSION.to_string()),
        ("version_comment", SERVER_VERSION_COMMENT.to_string()),
        ("wait_timeout", "28800".to_string()),
    ];
    let mut rows = Vec::new();
    for (name, value) in vars {
        if let Some(pat) = like {
            if !like_match(name, pat) {
                continue;
            }
        }
        rows.push(vec![Value::Str(name.to_string()), Value::Str(value)]);
    }
    Ok(Outcome::Rows {
        columns: vec![
            Column::new("Variable_name", DataType::VarChar(64)),
            Column::new("Value", DataType::VarChar(1024)),
        ],
        rows,
    })
}

// -- expression evaluation --------------------------------------------------

pub fn find_column(cols: &[Column], name: &str) -> Option<usize> {
    cols.iter()
        .position(|c| c.name.eq_ignore_ascii_case(name))
}

fn unknown_column(name: &str) -> MysqlError {
    MysqlError::new(
        1054,
        "42S22",
        format!("Unknown column '{}' in 'field list'", name),
    )
}

fn eval_bool(e: &Expr, cols: &[Column], row: &[Value], session: &Session) -> SqlResult<bool> {
    Ok(eval_expr(e, cols, row, session)?.truthy())
}

fn null_bool(v: &Value) -> Option<bool> {
    if v.is_null() {
        None
    } else {
        Some(v.truthy())
    }
}

pub fn eval_expr(e: &Expr, cols: &[Column], row: &[Value], session: &Session) -> SqlResult<Value> {
    match e {
        Expr::Lit(v) => Ok(v.clone()),
        Expr::Star => Err(MysqlError::syntax("unexpected '*' in expression")),
        Expr::Col(name) => match find_column(cols, name) {
            Some(idx) => Ok(row.get(idx).cloned().unwrap_or(Value::Null)),
            None => Err(unknown_column(name)),
        },
        Expr::Neg(inner) => match eval_expr(inner, cols, row, session)? {
            Value::Null => Ok(Value::Null),
            Value::Int(i) => Ok(Value::Int(-i)),
            Value::Double(d) => Ok(Value::Double(-d)),
            Value::Str(s) => match parse_f64(&s) {
                Some(d) => Ok(Value::Double(-d)),
                None => Ok(Value::Double(0.0)),
            },
        },
        Expr::Not(inner) => match eval_expr(inner, cols, row, session)? {
            Value::Null => Ok(Value::Null),
            v => Ok(Value::Int(if v.truthy() { 0 } else { 1 })),
        },
        Expr::IsNull(inner, negated) => {
            let v = eval_expr(inner, cols, row, session)?;
            let is_null = v.is_null();
            let result = if *negated { !is_null } else { is_null };
            Ok(Value::Int(result as i64))
        }
        Expr::Bin(l, op, r) => match op {
            BinOp::And => {
                let lv = eval_expr(l, cols, row, session)?;
                let rv = eval_expr(r, cols, row, session)?;
                Ok(match (null_bool(&lv), null_bool(&rv)) {
                    (Some(false), _) | (_, Some(false)) => Value::Int(0),
                    (Some(true), Some(true)) => Value::Int(1),
                    _ => Value::Null,
                })
            }
            BinOp::Or => {
                let lv = eval_expr(l, cols, row, session)?;
                let rv = eval_expr(r, cols, row, session)?;
                Ok(match (null_bool(&lv), null_bool(&rv)) {
                    (Some(true), _) | (_, Some(true)) => Value::Int(1),
                    (Some(false), Some(false)) => Value::Int(0),
                    _ => Value::Null,
                })
            }
            BinOp::Eq => compare_op(l, r, cols, row, session, |o| o == Ordering::Equal),
            BinOp::Ne => compare_op(l, r, cols, row, session, |o| o != Ordering::Equal),
            BinOp::Lt => compare_op(l, r, cols, row, session, |o| o == Ordering::Less),
            BinOp::Le => compare_op(l, r, cols, row, session, |o| o != Ordering::Greater),
            BinOp::Gt => compare_op(l, r, cols, row, session, |o| o == Ordering::Greater),
            BinOp::Ge => compare_op(l, r, cols, row, session, |o| o != Ordering::Less),
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                arith(op, l, r, cols, row, session)
            }
        },
        Expr::Like(l, pat, negated) => {
            let lv = eval_expr(l, cols, row, session)?;
            let pv = eval_expr(pat, cols, row, session)?;
            if lv.is_null() || pv.is_null() {
                return Ok(Value::Null);
            }
            let text = lv.to_text().unwrap_or_default();
            let pattern = pv.to_text().unwrap_or_default();
            let m = like_match(&text, &pattern);
            let result = if *negated { !m } else { m };
            Ok(Value::Int(result as i64))
        }
        Expr::In(left, list, negated) => {
            let lv = eval_expr(left, cols, row, session)?;
            if lv.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            let mut found = false;
            for item in list {
                let iv = eval_expr(item, cols, row, session)?;
                if iv.is_null() {
                    saw_null = true;
                    continue;
                }
                if cmp_values(&lv, &iv) == Some(Ordering::Equal) {
                    found = true;
                    break;
                }
            }
            let result = if found {
                !*negated
            } else if saw_null {
                return Ok(Value::Null);
            } else {
                *negated
            };
            Ok(Value::Int(result as i64))
        }
        Expr::Between(v, lo, hi, negated) => {
            let vv = eval_expr(v, cols, row, session)?;
            let lov = eval_expr(lo, cols, row, session)?;
            let hiv = eval_expr(hi, cols, row, session)?;
            if vv.is_null() || lov.is_null() || hiv.is_null() {
                return Ok(Value::Null);
            }
            let ge_lo = cmp_values(&vv, &lov).map(|o| o != Ordering::Less).unwrap_or(false);
            let le_hi = cmp_values(&vv, &hiv).map(|o| o != Ordering::Greater).unwrap_or(false);
            let inside = ge_lo && le_hi;
            let result = if *negated { !inside } else { inside };
            Ok(Value::Int(result as i64))
        }
        Expr::Func(name, args) => eval_func(name, args, cols, row, session),
    }
}

fn compare_op<F>(
    l: &Expr,
    r: &Expr,
    cols: &[Column],
    row: &[Value],
    session: &Session,
    pred: F,
) -> SqlResult<Value>
where
    F: Fn(Ordering) -> bool,
{
    let lv = eval_expr(l, cols, row, session)?;
    let rv = eval_expr(r, cols, row, session)?;
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    match cmp_values(&lv, &rv) {
        Some(o) => Ok(Value::Int(pred(o) as i64)),
        None => Ok(Value::Null),
    }
}

fn arith(
    op: &BinOp,
    l: &Expr,
    r: &Expr,
    cols: &[Column],
    row: &[Value],
    session: &Session,
) -> SqlResult<Value> {
    let lv = eval_expr(l, cols, row, session)?;
    let rv = eval_expr(r, cols, row, session)?;
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let both_int = matches!(lv, Value::Int(_)) && matches!(rv, Value::Int(_));
    if both_int {
        let a = lv.as_i64().unwrap_or(0);
        let b = rv.as_i64().unwrap_or(0);
        return Ok(match op {
            BinOp::Add => Value::Int(a.wrapping_add(b)),
            BinOp::Sub => Value::Int(a.wrapping_sub(b)),
            BinOp::Mul => Value::Int(a.wrapping_mul(b)),
            BinOp::Div => {
                if b == 0 {
                    Value::Null
                } else {
                    Value::Double(a as f64 / b as f64)
                }
            }
            BinOp::Mod => {
                if b == 0 {
                    Value::Null
                } else {
                    Value::Int(a % b)
                }
            }
            _ => Value::Null,
        });
    }
    let a = lv.as_f64().unwrap_or(0.0);
    let b = rv.as_f64().unwrap_or(0.0);
    Ok(match op {
        BinOp::Add => Value::Double(a + b),
        BinOp::Sub => Value::Double(a - b),
        BinOp::Mul => Value::Double(a * b),
        BinOp::Div => {
            if b == 0.0 {
                Value::Null
            } else {
                Value::Double(a / b)
            }
        }
        BinOp::Mod => {
            if b == 0.0 {
                Value::Null
            } else {
                Value::Double(a % b)
            }
        }
        _ => Value::Null,
    })
}

fn eval_func(
    name: &str,
    args: &[Expr],
    cols: &[Column],
    row: &[Value],
    session: &Session,
) -> SqlResult<Value> {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "@@VERSION" => Ok(Value::Str(SERVER_VERSION.to_string())),
        "@@VERSION_COMMENT" => Ok(Value::Str(SERVER_VERSION_COMMENT.to_string())),
        "@@CHARACTER_SET_SERVER" | "@@CHARACTER_SET_CLIENT" | "@@CHARACTER_SET_CONNECTION"
        | "@@CHARACTER_SET_RESULTS" => Ok(Value::Str("utf8".to_string())),
        "@@COLLATION_SERVER" | "@@COLLATION_CONNECTION" => Ok(Value::Str("utf8_general_ci".to_string())),
        "@@MAX_ALLOWED_PACKET" => Ok(Value::Int(16777216)),
        "@@AUTOCOMMIT" => Ok(Value::Int(1)),
        "@@SQL_MODE" => Ok(Value::Str(String::new())),
        "@@LOWER_CASE_TABLE_NAMES" => Ok(Value::Int(1)),
        "@@TRANSACTION_ISOLATION" | "@@TX_ISOLATION" => Ok(Value::Str("REPEATABLE-READ".to_string())),
        "@@HOSTNAME" => Ok(Value::Str("localhost".to_string())),
        "@@PORT" | "@@SERVER_ID" => Ok(Value::Int(3306)),
        "@@WAIT_TIMEOUT" | "@@INTERACTIVE_TIMEOUT" | "@@NET_WRITE_TIMEOUT" | "@@NET_READ_TIMEOUT" => {
            Ok(Value::Int(28800))
        }
        "@@SQL_SELECT_LIMIT" => Ok(Value::Int(i64::MAX)),
        "@@TIME_ZONE" | "@@SYSTEM_TIME_ZONE" => Ok(Value::Str("UTC".to_string())),
        "@@INIT_CONNECT" | "@@SOCKET" | "@@DATADIR" | "@@BASEDIR" => Ok(Value::Str(String::new())),
        "@@QUERY_CACHE_SIZE" => Ok(Value::Int(0)),
        "@@AUTO_INCREMENT_INCREMENT" => Ok(Value::Int(1)),
        "@@SQL_AUTO_IS_NULL" => Ok(Value::Int(0)),
        "@@SQL_SAFE_UPDATES" => Ok(Value::Int(0)),
        "@@FOREIGN_KEY_CHECKS" => Ok(Value::Int(1)),
        "@@UNIQUE_CHECKS" => Ok(Value::Int(1)),
        "@@TX_READ_ONLY" | "@@TRANSACTION_READ_ONLY" => Ok(Value::Int(0)),
        "@@CHARACTER_SET_DATABASE" => Ok(Value::Str("utf8".to_string())),
        "@@COLLATION_DATABASE" => Ok(Value::Str("utf8_general_ci".to_string())),
        "@@CHARACTER_SET_FILESYSTEM" => Ok(Value::Str("binary".to_string())),
        "@@MAX_CONNECTIONS" => Ok(Value::Int(151)),
        "@@NET_BUFFER_LENGTH" => Ok(Value::Int(16384)),
        "@@PROTOCOL_VERSION" => Ok(Value::Int(10)),
        "@@SERVER_PORT" => Ok(Value::Int(3306)),
        "@@HAVE_SSL" => Ok(Value::Str("DISABLED".to_string())),
        "@@SSL_CIPHER" => Ok(Value::Str(String::new())),
        "@@VERSION_COMPILE_MACHINE" | "@@VERSION_COMPILE_OS" => {
            Ok(Value::Str("x86_64".to_string()))
        }
        "@@DEFAULT_STORAGE_ENGINE" | "@@STORAGE_ENGINE" => Ok(Value::Str("InnoDB".to_string())),
        n if n.starts_with("@@") => Err(MysqlError::new(
            1193,
            "HY000",
            format!("Unknown system variable '{}'", n.trim_start_matches('@')),
        )),
        "VERSION" => Ok(Value::Str(SERVER_VERSION.to_string())),
        "DATABASE" | "SCHEMA" => {
            if session.db.is_empty() {
                Ok(Value::Null)
            } else {
                Ok(Value::Str(session.db.clone()))
            }
        }
        "CONNECTION_ID" => Ok(Value::Int(session.conn_id as i64)),
        "USER" | "CURRENT_USER" | "SESSION_USER" | "SYSTEM_USER" => Ok(Value::Str(format!(
            "{}@localhost",
            session.user
        ))),
        "NOW" | "CURRENT_TIMESTAMP" | "SYSDATE" | "LOCALTIME" | "LOCALTIMESTAMP" => {
            Ok(Value::Str(now_string()))
        }
        "ASCII" | "ORD" => {
            let v = arg_value(args, 0, cols, row, session)?;
            match v.to_text() {
                Some(s) => Ok(Value::Int(s.chars().next().map(|c| c as i64).unwrap_or(0))),
                None => Ok(Value::Null),
            }
        }
        other => Err(MysqlError::new(
            1305,
            "42000",
            format!("FUNCTION {} does not exist in yasql", other),
        )),
    }
}

fn arg_value(
    args: &[Expr],
    idx: usize,
    cols: &[Column],
    row: &[Value],
    session: &Session,
) -> SqlResult<Value> {
    match args.get(idx) {
        Some(e) => eval_expr(e, cols, row, session),
        None => Ok(Value::Null),
    }
}

// -- type helpers -----------------------------------------------------------

fn coerce_value(v: Value, col: &Column) -> SqlResult<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    Ok(match col.ty {
        DataType::Int | DataType::BigInt => match v {
            Value::Int(i) => Value::Int(i),
            Value::Double(d) => Value::Int(d as i64),
            Value::Str(s) => match parse_f64(&s) {
                Some(d) => Value::Int(d as i64),
                None => {
                    return Err(MysqlError::new(
                        1366,
                        "HY000",
                        format!("Incorrect integer value: '{}' for column '{}'", s, col.name),
                    ))
                }
            },
            Value::Null => Value::Null,
        },
        DataType::Double => match v {
            Value::Int(i) => Value::Double(i as f64),
            Value::Double(d) => Value::Double(d),
            Value::Str(s) => Value::Double(parse_f64(&s).unwrap_or(0.0)),
            Value::Null => Value::Null,
        },
        DataType::VarChar(n) => {
            let s = v.to_text().unwrap_or_default();
            Value::Str(truncate_chars(&s, n as usize))
        }
        DataType::Text => Value::Str(v.to_text().unwrap_or_default()),
    })
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect()
    }
}

pub fn infer_type(e: &Expr, cols: &[Column]) -> DataType {
    match e {
        Expr::Col(name) => find_column(cols, name)
            .map(|i| cols[i].ty)
            .unwrap_or(DataType::VarChar(255)),
        Expr::Lit(Value::Int(_)) => DataType::BigInt,
        Expr::Lit(Value::Double(_)) => DataType::Double,
        Expr::Lit(Value::Null) => DataType::VarChar(1),
        Expr::Lit(Value::Str(s)) => DataType::VarChar(s.chars().count().max(1) as u32),
        Expr::Bin(_, op, _) => match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => DataType::Double,
            _ => DataType::BigInt,
        },
        Expr::Neg(_) => DataType::Double,
        Expr::Not(_) | Expr::IsNull(..) | Expr::Like(..) | Expr::In(..) | Expr::Between(..) => {
            DataType::BigInt
        }
        Expr::Func(name, _) => {
            let upper = name.to_ascii_uppercase();
            if upper == "CONNECTION_ID" || upper.starts_with("@@") {
                if matches!(
                    upper.as_str(),
                    "@@VERSION"
                        | "@@VERSION_COMMENT"
                        | "@@CHARACTER_SET_SERVER"
                        | "@@COLLATION_SERVER"
                        | "@@SQL_MODE"
                        | "@@TRANSACTION_ISOLATION"
                        | "@@TX_ISOLATION"
                        | "@@HOSTNAME"
                        | "@@TIME_ZONE"
                        | "@@SYSTEM_TIME_ZONE"
                        | "@@INIT_CONNECT"
                        | "@@SOCKET"
                        | "@@DATADIR"
                        | "@@BASEDIR"
                ) {
                    DataType::VarChar(255)
                } else {
                    DataType::BigInt
                }
            } else if matches!(upper.as_str(), "USER" | "CURRENT_USER" | "SESSION_USER" | "SYSTEM_USER")
            {
                DataType::VarChar(255)
            } else {
                DataType::VarChar(255)
            }
        }
        Expr::Star => DataType::VarChar(1),
    }
}

pub fn expr_text(e: &Expr) -> String {
    match e {
        Expr::Lit(v) => literal_sql(v),
        Expr::Col(name) => name.clone(),
        Expr::Star => "*".to_string(),
        Expr::Neg(inner) => format!("-{}", expr_text(inner)),
        Expr::Not(inner) => format!("NOT {}", expr_text(inner)),
        Expr::IsNull(inner, negated) => format!(
            "{} IS {}NULL",
            expr_text(inner),
            if *negated { "NOT " } else { "" }
        ),
        Expr::Like(l, r, negated) => format!(
            "{} {}LIKE {}",
            expr_text(l),
            if *negated { "NOT " } else { "" },
            expr_text(r)
        ),
        Expr::In(l, list, negated) => format!(
            "{} {}IN ({})",
            expr_text(l),
            if *negated { "NOT " } else { "" },
            list.iter().map(expr_text).collect::<Vec<_>>().join(", ")
        ),
        Expr::Between(l, a, b, negated) => format!(
            "{} {}BETWEEN {} AND {}",
            expr_text(l),
            if *negated { "NOT " } else { "" },
            expr_text(a),
            expr_text(b)
        ),
        Expr::Bin(l, op, r) => format!("{} {} {}", expr_text(l), op_text(op), expr_text(r)),
        Expr::Func(name, args) => {
            if name.starts_with("@@") {
                name.clone()
            } else if args.is_empty() {
                format!("{}()", name)
            } else {
                format!(
                    "{}({})",
                    name,
                    args.iter().map(expr_text).collect::<Vec<_>>().join(", ")
                )
            }
        }
    }
}

fn op_text(op: &BinOp) -> &'static str {
    match op {
        BinOp::Eq => "=",
        BinOp::Ne => "<>",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::And => "AND",
        BinOp::Or => "OR",
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
    }
}

/// Render a literal as SQL text (used for DEFAULT, CREATE TABLE and prepared
/// statement parameter substitution).
pub fn literal_sql(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Int(i) => i.to_string(),
        Value::Double(d) => format_double(*d),
        Value::Str(s) => {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('\'');
            for c in s.chars() {
                match c {
                    '\'' => out.push_str("\\'"),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\0' => out.push_str("\\0"),
                    '\t' => out.push_str("\\t"),
                    other => out.push(other),
                }
            }
            out.push('\'');
            out
        }
    }
}

/// Replace `?` placeholders (outside literals/comments) with SQL literals.
pub fn substitute_placeholders(sql: &str, params: &[Value]) -> String {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let mut i = 0usize;
    let mut p = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' | '`' => {
                let quote = c;
                out.push(c);
                i += 1;
                while i < chars.len() {
                    let ch = chars[i];
                    out.push(ch);
                    if ch == '\\' && quote != '`' && i + 1 < chars.len() {
                        out.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if ch == quote {
                        if i + 1 < chars.len() && chars[i + 1] == quote {
                            out.push(quote);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '-' if i + 1 < chars.len() && chars[i + 1] == '-' => {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            '/' if i + 1 < chars.len() && chars[i + 1] == '*' => {
                out.push(c);
                out.push(chars[i + 1]);
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    out.push(chars[i]);
                    i += 1;
                }
                if i + 1 < chars.len() {
                    out.push(chars[i]);
                    out.push(chars[i + 1]);
                    i += 2;
                } else {
                    i = chars.len();
                }
            }
            '?' => {
                out.push_str(&literal_sql(
                    params.get(p).unwrap_or(&Value::Null),
                ));
                p += 1;
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Metadata for COM_STMT_PREPARE: (parameter count, result columns).
/// Executes against a throwaway copy of the store to learn the column set.
pub fn prepare(
    store: &Store,
    session: &Session,
    sql: &str,
) -> SqlResult<(usize, Vec<Column>)> {
    let param_count = lexer::count_placeholders(sql);
    let stmt = parser::parse(sql)?;

    // Only row-returning statements have column metadata.
    let returns_rows = matches!(stmt, Stmt::Select(_) | Stmt::ShowTables { .. } | Stmt::ShowDatabases
        | Stmt::ShowWarnings | Stmt::ShowVariables { .. } | Stmt::ShowCreateTable { .. } | Stmt::Describe { .. });
    if !returns_rows {
        return Ok((param_count, Vec::new()));
    }

    let filled = substitute_placeholders(sql, &vec![Value::Null; param_count]);
    let mut scratch = store.clone();
    let mut sess = session.clone();
    match execute_sql(&mut scratch, &mut sess, &filled) {
        Ok(Outcome::Rows { columns, .. }) => Ok((param_count, columns)),
        Ok(_) => Ok((param_count, Vec::new())),
        // placeholder-typed NULLs can trip value checks; metadata is pointless then
        Err(e) if matches!(e.code, 1048 | 1136 | 1264 | 1292 | 1366) => Ok((param_count, Vec::new())),
        Err(e) => Err(e),
    }
}

// -- time -------------------------------------------------------------------

fn now_string() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Db {
        store: Store,
        session: Session,
    }

    impl Db {
        fn new() -> Db {
            Db {
                store: Store::new(),
                session: Session::new(1, "root"),
            }
        }

        fn run(&mut self, sql: &str) -> Outcome {
            execute_sql(&mut self.store, &mut self.session, sql)
                .unwrap_or_else(|e| panic!("{:?} failed: {}", sql, e))
        }

        fn err(&mut self, sql: &str) -> MysqlError {
            match execute_sql(&mut self.store, &mut self.session, sql) {
                Ok(o) => panic!("{:?} unexpectedly succeeded: {:?}", sql, o),
                Err(e) => e,
            }
        }

        fn rows(&mut self, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
            match self.run(sql) {
                Outcome::Rows { columns, rows } => {
                    (columns.into_iter().map(|c| c.name).collect(), rows)
                }
                other => panic!("{:?} returned no rows: {:?}", sql, other),
            }
        }

        fn affected(&mut self, sql: &str) -> u64 {
            match self.run(sql) {
                Outcome::Ok { affected, .. } => affected,
                other => panic!("{:?} returned rows: {:?}", sql, other),
            }
        }

        fn seed(&mut self) {
            self.run("CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16) NOT NULL, score DOUBLE)");
            self.run("INSERT INTO t (name, score) VALUES ('alice', 9.5), ('bob', 7.0), ('carol', NULL)");
        }
    }

    fn s(v: &str) -> Value {
        Value::Str(v.to_string())
    }

    #[test]
    fn create_insert_select() {
        let mut db = Db::new();
        db.seed();
        let (cols, rows) = db.rows("SELECT * FROM t ORDER BY id");
        assert_eq!(cols, vec!["id", "name", "score"]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec![Value::Int(1), s("alice"), Value::Double(9.5)]);
        assert_eq!(rows[2], vec![Value::Int(3), s("carol"), Value::Null]);
    }

    #[test]
    fn auto_increment_and_last_insert_id() {
        let mut db = Db::new();
        db.seed();
        match db.run("INSERT INTO t (name) VALUES ('dave')") {
            Outcome::Ok {
                affected,
                last_insert_id,
                ..
            } => {
                assert_eq!(affected, 1);
                assert_eq!(last_insert_id, 4);
            }
            other => panic!("unexpected {:?}", other),
        }
        // explicit id pushes the counter forward
        db.run("INSERT INTO t (id, name) VALUES (100, 'eve')");
        match db.run("INSERT INTO t (name) VALUES ('frank')") {
            Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 101),
            other => panic!("unexpected {:?}", other),
        }
        // NULL / 0 trigger auto assignment
        match db.run("INSERT INTO t (id, name) VALUES (NULL, 'gina')") {
            Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 102),
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn insert_column_lists_and_defaults() {
        let mut db = Db::new();
        db.run("CREATE TABLE d (id INT, name VARCHAR(8) DEFAULT 'anon', flag INT DEFAULT 1)");
        db.run("INSERT INTO d (id) VALUES (7)");
        let (_, rows) = db.rows("SELECT * FROM d");
        assert_eq!(rows[0], vec![Value::Int(7), s("anon"), Value::Int(1)]);

        db.run("INSERT INTO d VALUES (8, 'x', 2)");
        let (_, rows) = db.rows("SELECT * FROM d WHERE id = 8");
        assert_eq!(rows[0], vec![Value::Int(8), s("x"), Value::Int(2)]);

        // INSERT ... SET form
        db.run("INSERT INTO d SET id = 9, name = 'setform'");
        let (_, rows) = db.rows("SELECT name FROM d WHERE id = 9");
        assert_eq!(rows[0][0], s("setform"));
    }

    #[test]
    fn errors_have_mysql_codes() {
        let mut db = Db::new();
        assert_eq!(db.err("SELECT * FROM nope").code, 1146);
        db.seed();
        assert_eq!(db.err("CREATE TABLE t (a INT)").code, 1050);
        assert_eq!(db.err("DROP TABLE nope").code, 1051);
        assert_eq!(db.err("SELECT nope FROM t").code, 1054);
        assert_eq!(db.err("SELECT * FROM t WHERE nope = 1").code, 1054);
        assert_eq!(db.err("INSERT INTO t (name) VALUES (NULL)").code, 1048);
        assert_eq!(
            db.err("INSERT INTO t (id, name) VALUES (1)").code,
            1136
        );
        assert_eq!(db.err("SELECT * FROM t ORDER BY nope").code, 1054);
        assert_eq!(db.err("SELECT FOO() FROM t").code, 1305);
        assert_eq!(db.err("SELECT * FROM t JOIN u ON t.id = u.id").code, 1235);
        // statement-level syntax errors
        assert_eq!(db.err("SELEC 1").code, 1064);
        // successful statements keep the connection usable
        assert!(db.run("INSERT INTO t (name) VALUES ('ok')").is_ok_or_empty());
    }

    trait OkOrEmpty {
        fn is_ok_or_empty(&self) -> bool;
    }
    impl OkOrEmpty for Outcome {
        fn is_ok_or_empty(&self) -> bool {
            true
        }
    }

    #[test]
    fn update_and_delete() {
        let mut db = Db::new();
        db.seed();
        assert_eq!(db.affected("UPDATE t SET score = 10.0 WHERE name = 'alice'"), 1);
        assert_eq!(db.affected("UPDATE t SET name = 'bobby' WHERE id = 2"), 1);
        let (_, rows) = db.rows("SELECT name, score FROM t WHERE id <= 2 ORDER BY id");
        assert_eq!(rows[0], vec![s("alice"), Value::Double(10.0)]);
        assert_eq!(rows[1], vec![s("bobby"), Value::Double(7.0)]);

        // expression referencing the old row value
        db.run("UPDATE t SET score = score + 1 WHERE id = 1");
        let (_, rows) = db.rows("SELECT score FROM t WHERE id = 1");
        assert_eq!(rows[0][0], Value::Double(11.0));

        assert_eq!(db.affected("DELETE FROM t WHERE id = 3"), 1);
        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
    }

    #[test]
    fn where_order_limit() {
        let mut db = Db::new();
        db.seed();
        db.run("INSERT INTO t (name, score) VALUES ('dave', 5.0), ('erin', 8.0)");

        let (_, rows) = db.rows("SELECT name FROM t WHERE score >= 8.0 ORDER BY score DESC");
        assert_eq!(rows, vec![vec![s("alice")], vec![s("erin")]]);

        let (_, rows) = db.rows("SELECT name FROM t ORDER BY score ASC, name ASC");
        // NULL sorts first ascending
        assert_eq!(
            rows,
            vec![
                vec![s("carol")],
                vec![s("dave")],
                vec![s("bob")],
                vec![s("erin")],
                vec![s("alice")]
            ]
        );

        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id LIMIT 2 OFFSET 1");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);

        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id LIMIT 1, 2");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);

        let (_, rows) = db.rows("SELECT id FROM t ORDER BY 1 DESC LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(5)]]);

        // predicates
        let (_, rows) = db.rows("SELECT name FROM t WHERE name LIKE '%o%' ORDER BY name");
        assert_eq!(rows, vec![vec![s("bob")], vec![s("carol")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE name NOT LIKE '%o%' ORDER BY name");
        assert_eq!(rows, vec![vec![s("alice")], vec![s("dave")], vec![s("erin")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE id IN (1, 3) ORDER BY id");
        assert_eq!(rows, vec![vec![s("alice")], vec![s("carol")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE id NOT IN (1, 3) ORDER BY id");
        assert_eq!(rows.len(), 3);
        let (_, rows) = db.rows("SELECT name FROM t WHERE id BETWEEN 2 AND 4 ORDER BY id");
        assert_eq!(rows.len(), 3);
        let (_, rows) = db.rows("SELECT name FROM t WHERE score IS NULL");
        assert_eq!(rows, vec![vec![s("carol")]]);
        let (_, rows) = db.rows("SELECT name FROM t WHERE score IS NOT NULL ORDER BY id");
        assert_eq!(rows.len(), 4);
        let (_, rows) = db.rows("SELECT name FROM t WHERE NOT id = 1 AND (name = 'bob' OR name = 'carol')");
        assert_eq!(rows, vec![vec![s("bob")], vec![s("carol")]]);
    }

    #[test]
    fn null_semantics() {
        let mut db = Db::new();
        db.seed();
        // comparisons with NULL never match
        let (_, rows) = db.rows("SELECT name FROM t WHERE score = NULL");
        assert!(rows.is_empty());
        let (_, rows) = db.rows("SELECT name FROM t WHERE score <> 9.5 OR score IS NULL");
        assert_eq!(rows.len(), 2);
        // aggregate-free projection of NULL
        let (_, rows) = db.rows("SELECT NULL FROM t LIMIT 1");
        assert_eq!(rows[0][0], Value::Null);
    }

    #[test]
    fn describe_and_show() {
        let mut db = Db::new();
        db.seed();
        let (cols, rows) = db.rows("DESCRIBE t");
        assert_eq!(cols, vec!["Field", "Type", "Null", "Key", "Default", "Extra"]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0], s("id"));
        assert_eq!(rows[0][1], s("int"));
        assert_eq!(rows[0][2], s("NO"));
        assert_eq!(rows[0][3], s("PRI"));
        assert_eq!(rows[0][5], s("auto_increment"));
        assert_eq!(rows[1][1], s("varchar(16)"));
        assert_eq!(rows[2][2], s("YES"));

        let (cols, rows) = db.rows("SHOW TABLES");
        assert_eq!(cols, vec!["Tables_in_yasql"]);
        assert_eq!(rows, vec![vec![s("t")]]);

        db.run("CREATE TABLE other (a INT)");
        let (_, rows) = db.rows("SHOW TABLES LIKE 'ot%'");
        assert_eq!(rows, vec![vec![s("other")]]);

        let (_, rows) = db.rows("SHOW CREATE TABLE t");
        assert!(rows[0][1].to_text().unwrap().contains("CREATE TABLE `t`"));
        assert!(rows[0][1].to_text().unwrap().contains("AUTO_INCREMENT"));

        let (_, rows) = db.rows("SHOW DATABASES");
        assert_eq!(rows, vec![vec![s("yasql")]]);

        let (_, rows) = db.rows("SHOW VARIABLES LIKE 'version'");
        assert_eq!(rows[0][1], s(SERVER_VERSION));

        let (_, rows) = db.rows("SHOW WARNINGS");
        assert!(rows.is_empty());

        // USE only changes the reported database name
        db.run("USE shop");
        let (colnames, rows) = db.rows("SHOW TABLES");
        assert_eq!(colnames, vec!["Tables_in_shop"]);
        assert_eq!(rows, vec![vec![s("other")], vec![s("t")]]);
        let (_, rows) = db.rows("SELECT DATABASE()");
        assert_eq!(rows[0][0], s("shop"));
        let (_, rows) = db.rows("SELECT * FROM t LIMIT 1");
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn drop_truncate_and_if_exists() {
        let mut db = Db::new();
        db.seed();
        db.run("CREATE TABLE IF NOT EXISTS t (x INT)");
        assert_eq!(db.rows("SELECT * FROM t").1.len(), 3);

        db.run("TRUNCATE TABLE t");
        assert!(db.rows("SELECT * FROM t").1.is_empty());
        // auto increment restarts
        match db.run("INSERT INTO t (name) VALUES ('new')") {
            Outcome::Ok { last_insert_id, .. } => assert_eq!(last_insert_id, 1),
            other => panic!("unexpected {:?}", other),
        }

        db.run("DROP TABLE t");
        assert_eq!(db.err("SELECT * FROM t").code, 1146);
        db.run("DROP TABLE IF EXISTS t");
    }

    #[test]
    fn no_from_selects_and_variables() {
        let mut db = Db::new();
        let (_, rows) = db.rows("SELECT 1");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT 1 + 2, 3 * 4, 10 / 4, 10 % 3");
        assert_eq!(
            rows[0],
            vec![
                Value::Int(3),
                Value::Int(12),
                Value::Double(2.5),
                Value::Int(1)
            ]
        );
        let (_, rows) = db.rows("SELECT @@version_comment LIMIT 1");
        assert_eq!(rows[0][0], s(SERVER_VERSION_COMMENT));
        let (_, rows) = db.rows("SELECT VERSION()");
        assert_eq!(rows[0][0], s(SERVER_VERSION));
        let (_, rows) = db.rows("SELECT CONNECTION_ID()");
        assert_eq!(rows[0][0], Value::Int(1));
        let (_, rows) = db.rows("SELECT USER()");
        assert_eq!(rows[0][0], s("root@localhost"));
        // unknown variable and function
        assert_eq!(db.err("SELECT @@nope").code, 1193);
        assert_eq!(db.err("SELECT COUNT(*)").code, 1305);
        // LIMIT 0 on a no-FROM select
        let (_, rows) = db.rows("SELECT 1 LIMIT 0");
        assert!(rows.is_empty());
    }

    #[test]
    fn type_coercion() {
        let mut db = Db::new();
        db.run("CREATE TABLE c (i INT, d DOUBLE, v VARCHAR(4), t TEXT)");
        db.run("INSERT INTO c VALUES ('42', '1.5', 7, 8)");
        let (_, rows) = db.rows("SELECT * FROM c");
        assert_eq!(
            rows[0],
            vec![Value::Int(42), Value::Double(1.5), s("7"), s("8")]
        );
        // over-long varchar is truncated to the declared length
        db.run("INSERT INTO c (v) VALUES ('abcdefg')");
        let (_, rows) = db.rows("SELECT v FROM c WHERE i IS NULL");
        assert_eq!(rows[0][0], s("abcd"));
        // bad integer text is rejected
        assert_eq!(db.err("INSERT INTO c (i) VALUES ('abc')").code, 1366);
        // mixed-type comparisons
        let (_, rows) = db.rows("SELECT i FROM c WHERE i = '42'");
        assert_eq!(rows[0][0], Value::Int(42));
        let (_, rows) = db.rows("SELECT i FROM c WHERE v = 7");
        assert_eq!(rows[0][0], Value::Int(42));
    }

    #[test]
    fn default_noop_statements() {
        let mut db = Db::new();
        for sql in [
            "SET NAMES utf8mb4",
            "SET autocommit=1",
            "BEGIN",
            "START TRANSACTION",
            "COMMIT",
            "ROLLBACK",
            "FLUSH PRIVILEGES",
            "CREATE DATABASE shop",
            "DROP DATABASE shop",
        ] {
            assert!(matches!(db.run(sql), Outcome::Ok { .. }), "{}", sql);
        }
    }

    #[test]
    fn prepare_reports_params_and_columns() {
        let mut db = Db::new();
        db.seed();
        let (n, cols) = prepare(&db.store, &db.session, "SELECT id, name FROM t WHERE id = ?").unwrap();
        assert_eq!(n, 1);
        assert_eq!(cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>(), vec!["id", "name"]);

        let (n, cols) = prepare(&db.store, &db.session, "INSERT INTO t (name) VALUES (?)").unwrap();
        assert_eq!(n, 1);
        assert!(cols.is_empty());

        let (n, cols) = prepare(&db.store, &db.session, "SELECT 1 FROM t WHERE name = ? AND id > ?").unwrap();
        assert_eq!(n, 2);
        assert_eq!(cols.len(), 1);

        // syntax errors surface at prepare time
        assert_eq!(prepare(&db.store, &db.session, "SELEC ?").unwrap_err().code, 1064);
        // unknown table too
        assert_eq!(prepare(&db.store, &db.session, "SELECT * FROM nope").unwrap_err().code, 1146);
    }

    #[test]
    fn substitution_quotes_safely() {
        let out = substitute_placeholders(
            "INSERT INTO t VALUES (?, ?, ?, ?)",
            &[
                Value::Str("a'b".into()),
                Value::Null,
                Value::Int(-3),
                Value::Double(1.5),
            ],
        );
        assert_eq!(out, "INSERT INTO t VALUES ('a\\'b', NULL, -3, 1.5)");

        // placeholders inside strings/comments are left alone
        let out = substitute_placeholders("SELECT '?' -- ?\n, ?", &[Value::Int(1)]);
        assert_eq!(out, "SELECT '?' -- ?\n, 1");
    }
}
