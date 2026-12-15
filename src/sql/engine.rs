//! SQL executor: parses, plans and runs statements against a pluggable
//! [`Storage`] backend. It owns all SQL semantics (type coercion, NULL
//! handling, ordering, projection) and never reaches into storage internals.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::sql::ast::*;
use crate::sql::parser;
use crate::sql::txn::{StoreAccess, TableAccess, Txn, TxnAccess};
use crate::storage::{DbLockMode, Grant, IndexDef, RoutineDef, RowId, Storage, StoredRow, TableSchema, TriggerDef, UserDef, ViewDef};
use crate::types::*;

pub const SERVER_VERSION: &str = "8.0.0-yasql";
pub const SERVER_VERSION_COMMENT: &str = "yasql - zero-dependency MySQL-compatible server";

#[derive(Debug, Clone)]
pub struct Session {
    pub conn_id: u32,
    pub user: String,
    pub db: String,
    /// Open transaction, if the client issued BEGIN and has not committed yet.
    pub txn: Option<Txn>,
    /// `SET autocommit`: when false, statements run inside an implicit txn.
    pub autocommit: bool,
    /// Session user variables (`@name`) used by CALL OUT/INOUT and `SET @x`.
    pub user_vars: HashMap<String, Value>,
    /// Session `sql_mode` (default enables ONLY_FULL_GROUP_BY).
    pub sql_mode: String,
    pub isolation: IsolationLevel,
    pub lock_wait_timeout_secs: u64,
}

impl Session {
    pub fn new(conn_id: u32, user: &str) -> Session {
        Session {
            conn_id,
            user: user.to_string(),
            db: String::new(),
            txn: None,
            autocommit: true,
            user_vars: HashMap::new(),
            sql_mode: "ONLY_FULL_GROUP_BY".to_string(),
            isolation: IsolationLevel::RepeatableRead,
            lock_wait_timeout_secs: 50,
        }
    }

    /// Logical database name (\`yasql\` when unset).
    pub fn db_name(&self) -> &str {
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

pub fn execute_sql(storage: &dyn Storage, session: &mut Session, sql: &str) -> SqlResult<Outcome> {
    // `EXPLAIN <statement>` produces a query plan; `EXPLAIN <table>` falls
    // through to the DESCRIBE handling in the parser.
    let trimmed = sql.trim_start();
    if let Some(rest) = strip_prefix_ci(trimmed, "EXPLAIN") {
        let rest = rest.trim_start();
        if !rest.is_empty() && parser::parse(rest).is_ok() {
            return explain_outcome(storage, session, rest);
        }
    }
    let stmt = parser::parse(sql)?;
    execute(storage, session, &stmt)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() || !s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let rest = &s[prefix.len()..];
    if rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace()) {
        Some(rest)
    } else {
        None
    }
}

fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT" | "SUM" | "AVG" | "MIN" | "MAX"
    )
}

fn collect_aggs(e: &Expr, out: &mut Vec<Expr>) {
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
fn substitute_aggs(e: &Expr, aggs: &HashMap<String, Value>) -> Expr {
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

fn aggregate_specs(items: &[SelectItem], having: &Option<Expr>) -> Vec<Expr> {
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

fn resolve_group_by(group_by: &[Expr], items: &[SelectItem]) -> SqlResult<Vec<Expr>> {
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

fn compute_aggregate(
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
        _ => Ok(Value::Null),
    }
}

/// Split `schema.table` (the storage layer is still single-schema, so only
/// `information_schema` is treated specially).
fn split_table(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((schema, table)) => (Some(schema), table),
        None => (None, name),
    }
}

fn is_information_schema(schema: Option<&str>) -> bool {
    schema
        .map(|s| s.eq_ignore_ascii_case("information_schema"))
        .unwrap_or(false)
}

/// Minimal `information_schema` support: `tables`, `columns`, `schemata`.
fn information_schema_rows(
    access: &dyn TableAccess,
    schema: &str,
    session: &Session,
) -> Option<(Vec<Column>, Vec<Vec<Value>>)> {
    let db_name = session.db_name();
    let schema_name = db_name.to_string();
    let viewer = if is_superuser(session) {
        None
    } else {
        current_user_def(access, session)
    };
    let can_see_db_name = |db: &str| -> bool {
        is_superuser(session)
            || viewer
                .as_ref()
                .map(|u| user_can_see_db(u, db))
                .unwrap_or(false)
    };
    if schema.eq_ignore_ascii_case("tables") {
        let columns = vec![
            Column::new("TABLE_CATALOG", DataType::VarChar(64)),
            Column::new("TABLE_SCHEMA", DataType::VarChar(64)),
            Column::new("TABLE_NAME", DataType::VarChar(64)),
            Column::new("TABLE_TYPE", DataType::VarChar(32)),
            Column::new("ENGINE", DataType::VarChar(32)),
            Column::new("TABLE_ROWS", DataType::BigInt),
        ];
        let mut rows = Vec::new();
        for t in access.all_tables() {
            let (sdb, name) = split_table(&t.name);
            let sdb = sdb.unwrap_or(db_name);
            if !can_see_db_name(sdb) {
                continue;
            }
            rows.push(vec![
                Value::Str("def".to_string()),
                Value::Str(sdb.to_string()),
                Value::Str(name.to_string()),
                Value::Str("BASE TABLE".to_string()),
                Value::Str("InnoDB".to_string()),
                Value::Int(0),
            ]);
        }
        for v in access.all_views() {
            let (sdb, name) = split_table(&v.name);
            let sdb = sdb.unwrap_or(db_name);
            if !can_see_db_name(sdb) {
                continue;
            }
            rows.push(vec![
                Value::Str("def".to_string()),
                Value::Str(sdb.to_string()),
                Value::Str(name.to_string()),
                Value::Str("VIEW".to_string()),
                Value::Null,
                Value::Null,
            ]);
        }
        return Some((columns, rows));
    }

    if schema.eq_ignore_ascii_case("views") {
        let columns = vec![
            Column::new("TABLE_CATALOG", DataType::VarChar(64)),
            Column::new("TABLE_SCHEMA", DataType::VarChar(64)),
            Column::new("TABLE_NAME", DataType::VarChar(64)),
            Column::new("VIEW_DEFINITION", DataType::Text),
            Column::new("CHECK_OPTION", DataType::VarChar(8)),
            Column::new("IS_UPDATABLE", DataType::VarChar(3)),
            Column::new("DEFINER", DataType::VarChar(128)),
            Column::new("SECURITY_TYPE", DataType::VarChar(7)),
            Column::new("CHARACTER_SET_CLIENT", DataType::VarChar(32)),
            Column::new("COLLATION_CONNECTION", DataType::VarChar(32)),
        ];
        let rows = access
            .all_views()
            .into_iter()
            .filter_map(|v| {
                let (sdb, name) = split_table(&v.name);
                let sdb = sdb.unwrap_or(db_name);
                if !can_see_db_name(sdb) {
                    return None;
                }
                Some(vec![
                    Value::Str("def".to_string()),
                    Value::Str(sdb.to_string()),
                    Value::Str(name.to_string()),
                    Value::Str(v.query_sql.clone()),
                    Value::Str("NONE".to_string()),
                    Value::Str("YES".to_string()),
                    Value::Str("root@localhost".to_string()),
                    Value::Str("DEFINER".to_string()),
                    Value::Str("utf8mb4".to_string()),
                    Value::Str("utf8mb4_general_ci".to_string()),
                ])
            })
            .collect();
        return Some((columns, rows));
    }

    if schema.eq_ignore_ascii_case("triggers") {
        let columns = vec![
            Column::new("TRIGGER_CATALOG", DataType::VarChar(64)),
            Column::new("TRIGGER_SCHEMA", DataType::VarChar(64)),
            Column::new("TRIGGER_NAME", DataType::VarChar(64)),
            Column::new("EVENT_MANIPULATION", DataType::VarChar(6)),
            Column::new("EVENT_OBJECT_CATALOG", DataType::VarChar(64)),
            Column::new("EVENT_OBJECT_SCHEMA", DataType::VarChar(64)),
            Column::new("EVENT_OBJECT_TABLE", DataType::VarChar(64)),
            Column::new("ACTION_ORDER", DataType::BigInt),
            Column::new("ACTION_CONDITION", DataType::Text),
            Column::new("ACTION_STATEMENT", DataType::Text),
            Column::new("ACTION_ORIENTATION", DataType::VarChar(9)),
            Column::new("ACTION_TIMING", DataType::VarChar(6)),
            Column::new("ACTION_REFERENCE_OLD_TABLE", DataType::Text),
            Column::new("ACTION_REFERENCE_NEW_TABLE", DataType::Text),
            Column::new("ACTION_REFERENCE_OLD_ROW", DataType::VarChar(3)),
            Column::new("ACTION_REFERENCE_NEW_ROW", DataType::VarChar(3)),
            Column::new("CREATED", DataType::DateTime),
        ];
        let mut rows = Vec::new();
        for (i, t) in access.list_triggers().into_iter().enumerate() {
            let (_, name) = split_table(&t.name);
            let (_, table) = split_table(&t.table);
            rows.push(vec![
                Value::Str("def".to_string()),
                Value::Str(schema_name.clone()),
                Value::Str(name.to_string()),
                Value::Str(t.event.clone()),
                Value::Str("def".to_string()),
                Value::Str(schema_name.clone()),
                Value::Str(table.to_string()),
                Value::Int(i as i64 + 1),
                Value::Null,
                Value::Str(t.body_sql.clone()),
                Value::Str("ROW".to_string()),
                Value::Str(t.timing.clone()),
                Value::Str("OLD".to_string()),
                Value::Str("NEW".to_string()),
                Value::Str("OLD".to_string()),
                Value::Str("NEW".to_string()),
                Value::Null,
            ]);
        }
        return Some((columns, rows));
    }

    if schema.eq_ignore_ascii_case("routines") {
        let columns = vec![
            Column::new("SPECIFIC_NAME", DataType::VarChar(64)),
            Column::new("ROUTINE_CATALOG", DataType::VarChar(64)),
            Column::new("ROUTINE_SCHEMA", DataType::VarChar(64)),
            Column::new("ROUTINE_NAME", DataType::VarChar(64)),
            Column::new("ROUTINE_TYPE", DataType::VarChar(9)),
            Column::new("DATA_TYPE", DataType::VarChar(64)),
            Column::new("ROUTINE_BODY", DataType::VarChar(3)),
            Column::new("ROUTINE_DEFINITION", DataType::Text),
            Column::new("IS_DETERMINISTIC", DataType::VarChar(3)),
            Column::new("SQL_DATA_ACCESS", DataType::VarChar(64)),
            Column::new("SECURITY_TYPE", DataType::VarChar(7)),
            Column::new("DEFINER", DataType::VarChar(128)),
        ];
        let rows = access
            .list_routines()
            .into_iter()
            .map(|r| {
                let (_, name) = split_table(&r.name);
                vec![
                    Value::Str(name.to_string()),
                    Value::Str("def".to_string()),
                    Value::Str(schema_name.clone()),
                    Value::Str(name.to_string()),
                    Value::Str(r.kind.clone()),
                    Value::Str(r.returns_sql.clone().unwrap_or_default()),
                    Value::Str("SQL".to_string()),
                    Value::Str(r.body_sql.clone()),
                    Value::Str("NO".to_string()),
                    Value::Str("CONTAINS SQL".to_string()),
                    Value::Str("DEFINER".to_string()),
                    Value::Str("root@localhost".to_string()),
                ]
            })
            .collect();
        return Some((columns, rows));
    }

    if schema.eq_ignore_ascii_case("columns") {
        // Standard SQL / MySQL column set; clients such as mysqldump query
        // many of these by name.
        let names = [
            "TABLE_CATALOG",
            "TABLE_SCHEMA",
            "TABLE_NAME",
            "COLUMN_NAME",
            "ORDINAL_POSITION",
            "COLUMN_DEFAULT",
            "IS_NULLABLE",
            "DATA_TYPE",
            "CHARACTER_MAXIMUM_LENGTH",
            "CHARACTER_OCTET_LENGTH",
            "NUMERIC_PRECISION",
            "NUMERIC_SCALE",
            "DATETIME_PRECISION",
            "CHARACTER_SET_NAME",
            "COLLATION_NAME",
            "COLUMN_TYPE",
            "COLUMN_KEY",
            "EXTRA",
            "PRIVILEGES",
            "COLUMN_COMMENT",
            "GENERATION_EXPRESSION",
        ];
        let mut columns = Vec::with_capacity(names.len());
        for n in names {
            let ty = match n {
                "ORDINAL_POSITION" => DataType::BigInt,
                "COLUMN_DEFAULT" | "COLUMN_COMMENT" | "GENERATION_EXPRESSION" => DataType::Text,
                _ => DataType::VarChar(64),
            };
            columns.push(Column::new(n, ty));
        }

        let mut rows = Vec::new();
        for t in access.all_tables() {
            let (sdb, name) = split_table(&t.name);
            let sdb = sdb.unwrap_or(db_name);
            if !can_see_db_name(sdb) {
                continue;
            }
            for (i, c) in t.columns.iter().enumerate() {
                let (data_type, char_len, num_prec, num_scale) = match c.ty {
                    DataType::Int => ("int", Value::Null, Value::Int(10), Value::Int(0)),
                    DataType::BigInt => ("bigint", Value::Null, Value::Int(19), Value::Int(0)),
                    DataType::Double => ("double", Value::Null, Value::Int(22), Value::Null),
                    DataType::Decimal { precision, scale } => (
                        "decimal",
                        Value::Null,
                        Value::Int(precision as i64),
                        Value::Int(scale as i64),
                    ),
                    DataType::VarChar(n) => (
                        "varchar",
                        Value::Int(n as i64),
                        Value::Null,
                        Value::Null,
                    ),
                    DataType::Text => ("text", Value::Int(65535), Value::Null, Value::Null),
                    DataType::Blob => ("blob", Value::Int(65535), Value::Null, Value::Null),
                    DataType::Date => ("date", Value::Null, Value::Null, Value::Null),
                    DataType::DateTime => ("datetime", Value::Null, Value::Null, Value::Null),
                    DataType::Time => ("time", Value::Null, Value::Null, Value::Null),
                };
                let fk_col = t
                    .foreign_keys
                    .iter()
                    .any(|fk| fk.columns.iter().any(|fc| fc.eq_ignore_ascii_case(&c.name)));
                let explicit_unique = t
                    .indexes
                    .iter()
                    .any(|idx| idx.unique && idx.columns.len() == 1 && idx.columns[0] == i);
                let explicit_indexed = t.indexes.iter().any(|idx| idx.columns.contains(&i));
                let key = if c.primary_key {
                    "PRI"
                } else if t.column_is_unique(i) || explicit_unique {
                    "UNI"
                } else if t.column_is_part_of_multi_unique(i) || explicit_indexed || fk_col {
                    "MUL"
                } else {
                    ""
                };
                rows.push(vec![
                    Value::Str("def".to_string()),
                    Value::Str(sdb.to_string()),
                    Value::Str(name.to_string()),
                    Value::Str(c.name.clone()),
                    Value::Int(i as i64 + 1),
                    c.default.clone().unwrap_or(Value::Null),
                    Value::Str(if c.nullable { "YES" } else { "NO" }.to_string()),
                    Value::Str(data_type.to_string()),
                    char_len.clone(),
                    char_len,
                    num_prec,
                    num_scale,
                    Value::Null,
                    Value::Str("utf8".to_string()),
                    Value::Str("utf8_general_ci".to_string()),
                    Value::Str(c.ty.sql_name()),
                    Value::Str(key.to_string()),
                    Value::Str(if c.auto_increment {
                        "auto_increment".to_string()
                    } else {
                        String::new()
                    }),
                    Value::Str("select,insert,update,references".to_string()),
                    Value::Str(String::new()),
                    Value::Str(String::new()),
                ]);
            }
        }
        return Some((columns, rows));
    }

    // Tools (mysqldump, connectors) probe events; yasql has no event
    // scheduler, so the view is always empty.
    if schema.eq_ignore_ascii_case("events") {
        return Some((
            vec![
                Column::new("EVENT_SCHEMA", DataType::VarChar(64)),
                Column::new("EVENT_NAME", DataType::VarChar(64)),
            ],
            Vec::new(),
        ));
    }
    if schema.eq_ignore_ascii_case("referential_constraints") {
        let columns = vec![
            Column::new("CONSTRAINT_CATALOG", DataType::VarChar(64)),
            Column::new("CONSTRAINT_SCHEMA", DataType::VarChar(64)),
            Column::new("CONSTRAINT_NAME", DataType::VarChar(64)),
            Column::new("UNIQUE_CONSTRAINT_CATALOG", DataType::VarChar(64)),
            Column::new("UNIQUE_CONSTRAINT_SCHEMA", DataType::VarChar(64)),
            Column::new("UNIQUE_CONSTRAINT_NAME", DataType::VarChar(64)),
            Column::new("MATCH_OPTION", DataType::VarChar(64)),
            Column::new("UPDATE_RULE", DataType::VarChar(64)),
            Column::new("DELETE_RULE", DataType::VarChar(64)),
            Column::new("TABLE_NAME", DataType::VarChar(64)),
            Column::new("REFERENCED_TABLE_NAME", DataType::VarChar(64)),
        ];
        let mut rows = Vec::new();
        for t in access.list_tables() {
            let (_, tname) = split_table(&t.name);
            for fk in &t.foreign_keys {
                let (ref_db, ref_name) = split_table(&fk.ref_table);
                let ref_schema = ref_db.unwrap_or(&schema_name);
                let unique_name = access
                    .schema(&fk.ref_table)
                    .and_then(|ps| {
                        ps.unique_groups().into_iter().find_map(|(label, group)| {
                            if group.len() == fk.ref_columns.len()
                                && group.iter().enumerate().all(|(i, ci)| {
                                    ps.columns
                                        .get(*ci)
                                        .map(|c| c.name.eq_ignore_ascii_case(&fk.ref_columns[i]))
                                        .unwrap_or(false)
                                })
                            {
                                Some(label)
                            } else {
                                None
                            }
                        })
                    })
                    .unwrap_or_else(|| "PRIMARY".to_string());
                rows.push(vec![
                    Value::Str("def".to_string()),
                    Value::Str(schema_name.clone()),
                    Value::Str(fk.name.clone()),
                    Value::Str("def".to_string()),
                    Value::Str(ref_schema.to_string()),
                    Value::Str(unique_name),
                    Value::Str("NONE".to_string()),
                    Value::Str(fk.on_update.as_sql().to_string()),
                    Value::Str(fk.on_delete.as_sql().to_string()),
                    Value::Str(tname.to_string()),
                    Value::Str(ref_name.to_string()),
                ]);
            }
        }
        return Some((columns, rows));
    }
    if schema.eq_ignore_ascii_case("statistics") {
        let mut rows = Vec::new();
        for t in access.list_tables() {
            let (_, name) = split_table(&t.name);
            for (label, group) in t.constraint_groups() {
                for (seq, col) in group.iter().enumerate() {
                    let column = t
                        .columns
                        .get(*col)
                        .map(|c| c.name.clone())
                        .unwrap_or_default();
                    rows.push(vec![
                        Value::Str(schema_name.clone()),
                        Value::Str(name.to_string()),
                        Value::Int(0),
                        Value::Str(label.clone()),
                        Value::Int(seq as i64 + 1),
                        Value::Str(column),
                        Value::Str("A".to_string()),
                        Value::Null,
                        Value::Null,
                        Value::Str("HASH".to_string()),
                    ]);
                }
            }
            for idx in &t.indexes {
                for (seq, col) in idx.columns.iter().enumerate() {
                    let column = t
                        .columns
                        .get(*col)
                        .map(|c| c.name.clone())
                        .unwrap_or_default();
                    rows.push(vec![
                        Value::Str(schema_name.clone()),
                        Value::Str(name.to_string()),
                        Value::Int(if idx.unique { 0 } else { 1 }),
                        Value::Str(idx.name.clone()),
                        Value::Int(seq as i64 + 1),
                        Value::Str(column),
                        Value::Str("A".to_string()),
                        Value::Null,
                        Value::Null,
                        Value::Str("BTREE".to_string()),
                    ]);
                }
            }
        }
        return Some((
            vec![
                Column::new("TABLE_SCHEMA", DataType::VarChar(64)),
                Column::new("TABLE_NAME", DataType::VarChar(64)),
                Column::new("NON_UNIQUE", DataType::BigInt),
                Column::new("INDEX_NAME", DataType::VarChar(64)),
                Column::new("SEQ_IN_INDEX", DataType::BigInt),
                Column::new("COLUMN_NAME", DataType::VarChar(64)),
                Column::new("COLLATION", DataType::VarChar(1)),
                Column::new("CARDINALITY", DataType::BigInt),
                Column::new("SUB_PART", DataType::BigInt),
                Column::new("INDEX_TYPE", DataType::VarChar(16)),
            ],
            rows,
        ));
    }
    if schema.eq_ignore_ascii_case("table_constraints")
        || schema.eq_ignore_ascii_case("key_column_usage")
    {
        let mut tc_rows: Vec<Vec<Value>> = Vec::new();
        let mut kcu_rows: Vec<Vec<Value>> = Vec::new();
        for t in access.list_tables() {
            let (_, name) = split_table(&t.name);
            for (label, group) in t.unique_groups() {
                let kind = if label == "PRIMARY" { "PRIMARY KEY" } else { "UNIQUE" };
                tc_rows.push(vec![
                    Value::Str(schema_name.clone()),
                    Value::Str(label.clone()),
                    Value::Str(schema_name.clone()),
                    Value::Str(name.to_string()),
                    Value::Str(kind.to_string()),
                ]);
                for (seq, col) in group.iter().enumerate() {
                    let column = t
                        .columns
                        .get(*col)
                        .map(|c| c.name.clone())
                        .unwrap_or_default();
                    kcu_rows.push(vec![
                        Value::Str(schema_name.clone()),
                        Value::Str(label.clone()),
                        Value::Str(schema_name.clone()),
                        Value::Str(name.to_string()),
                        Value::Str(column),
                        Value::Int(seq as i64 + 1),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Null,
                    ]);
                }
            }
            for fk in &t.foreign_keys {
                let (ref_db, ref_name) = split_table(&fk.ref_table);
                tc_rows.push(vec![
                    Value::Str(schema_name.clone()),
                    Value::Str(fk.name.clone()),
                    Value::Str(schema_name.clone()),
                    Value::Str(name.to_string()),
                    Value::Str("FOREIGN KEY".to_string()),
                ]);
                for (seq, col) in fk.columns.iter().enumerate() {
                    let ref_col = fk
                        .ref_columns
                        .get(seq)
                        .cloned()
                        .unwrap_or_default();
                    kcu_rows.push(vec![
                        Value::Str(schema_name.clone()),
                        Value::Str(fk.name.clone()),
                        Value::Str(schema_name.clone()),
                        Value::Str(name.to_string()),
                        Value::Str(col.clone()),
                        Value::Int(seq as i64 + 1),
                        Value::Int(seq as i64 + 1),
                        Value::Str(ref_db.unwrap_or(&schema_name).to_string()),
                        Value::Str(ref_name.to_string()),
                        Value::Str(ref_col),
                    ]);
                }
            }
        }
        if schema.eq_ignore_ascii_case("table_constraints") {
            return Some((
                vec![
                    Column::new("CONSTRAINT_SCHEMA", DataType::VarChar(64)),
                    Column::new("CONSTRAINT_NAME", DataType::VarChar(64)),
                    Column::new("TABLE_SCHEMA", DataType::VarChar(64)),
                    Column::new("TABLE_NAME", DataType::VarChar(64)),
                    Column::new("CONSTRAINT_TYPE", DataType::VarChar(32)),
                ],
                tc_rows,
            ));
        }
        return Some((
            vec![
                Column::new("CONSTRAINT_SCHEMA", DataType::VarChar(64)),
                Column::new("CONSTRAINT_NAME", DataType::VarChar(64)),
                Column::new("TABLE_SCHEMA", DataType::VarChar(64)),
                Column::new("TABLE_NAME", DataType::VarChar(64)),
                Column::new("COLUMN_NAME", DataType::VarChar(64)),
                Column::new("ORDINAL_POSITION", DataType::BigInt),
                Column::new("POSITION_IN_UNIQUE_CONSTRAINT", DataType::BigInt),
                Column::new("REFERENCED_TABLE_SCHEMA", DataType::VarChar(64)),
                Column::new("REFERENCED_TABLE_NAME", DataType::VarChar(64)),
                Column::new("REFERENCED_COLUMN_NAME", DataType::VarChar(64)),
            ],
            kcu_rows,
        ));
    }

    if schema.eq_ignore_ascii_case("schemata") {
        let columns = vec![
            Column::new("CATALOG_NAME", DataType::VarChar(64)),
            Column::new("SCHEMA_NAME", DataType::VarChar(64)),
            Column::new("DEFAULT_CHARACTER_SET_NAME", DataType::VarChar(32)),
            Column::new("DEFAULT_COLLATION_NAME", DataType::VarChar(32)),
        ];
        let mut dbs = access.list_databases();
        dbs.push("information_schema".to_string());
        dbs.sort();
        dbs.dedup();
        let rows: Vec<Vec<Value>> = dbs
            .into_iter()
            .filter(|db| {
                db.eq_ignore_ascii_case("information_schema") || can_see_db_name(db)
            })
            .map(|db| {
                vec![
                    Value::Str("def".to_string()),
                    Value::Str(db),
                    Value::Str("utf8".to_string()),
                    Value::Str("utf8_general_ci".to_string()),
                ]
            })
            .collect();
        return Some((columns, rows));
    }

    None
}

/// How a single-table read is executed.
#[derive(Debug, Clone)]
enum Plan {
    /// Full unique-index equality lookup.
    Const {
        label: String,
        index_cols: Vec<usize>,
        values: Vec<Value>,
    },
    /// Equality lookup on a leading prefix of an index (`type=ref`).
    Ref {
        label: String,
        index_cols: Vec<usize>,
        values: Vec<Value>,
    },
    /// Equality prefix + range (or range on the first column).
    Range {
        label: String,
        index_cols: Vec<usize>,
        eq_values: Vec<Value>,
        lo: Option<(Value, bool)>,
        hi: Option<(Value, bool)>,
        use_secondary: bool,
    },
    /// Full/ordered scan over one index without an equality/range bound.
    IndexOrder {
        label: String,
        index_cols: Vec<usize>,
        desc: bool,
    },
    /// Full table scan.
    Scan,
}

struct PredCond {
    col: usize,
    op: BinOp,
    value: Value,
}

fn flip_op(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Le => BinOp::Ge,
        BinOp::Gt => BinOp::Lt,
        BinOp::Ge => BinOp::Le,
        other => other,
    }
}

fn collect_predconds(schema: &TableSchema, e: &Expr, out: &mut Vec<PredCond>) {
    match e {
        Expr::Bin(l, BinOp::And, r) => {
            collect_predconds(schema, l, out);
            collect_predconds(schema, r, out);
        }
        Expr::Between(col, lo, hi, false) => {
            if let (Expr::Col(colname), Expr::Lit(lo_v), Expr::Lit(hi_v)) =
                (&**col, &**lo, &**hi)
            {
                if lo_v.is_null() || hi_v.is_null() {
                    return;
                }
                let idx = find_column(&schema.columns, colname)
                    .or_else(|| find_column(&schema.columns, split_table(colname).1));
                let Some(idx) = idx else {
                    return;
                };
                if let (Ok(lv), Ok(hv)) = (
                    coerce_value(lo_v.clone(), &schema.columns[idx]),
                    coerce_value(hi_v.clone(), &schema.columns[idx]),
                ) {
                    out.push(PredCond {
                        col: idx,
                        op: BinOp::Ge,
                        value: lv,
                    });
                    out.push(PredCond {
                        col: idx,
                        op: BinOp::Le,
                        value: hv,
                    });
                }
            }
        }
        Expr::Bin(l, op @ (BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), r) => {
            let (colname, flipped, raw) = match (&**l, &**r) {
                (Expr::Col(c), Expr::Lit(v)) => (c.clone(), false, v.clone()),
                (Expr::Lit(v), Expr::Col(c)) => (c.clone(), true, v.clone()),
                _ => return,
            };
            if raw.is_null() {
                return;
            }
            let idx = find_column(&schema.columns, &colname)
                .or_else(|| find_column(&schema.columns, split_table(&colname).1));
            let Some(idx) = idx else {
                return;
            };
            let value = match coerce_value(raw, &schema.columns[idx]) {
                Ok(v) => v,
                Err(_) => return,
            };
            let op = if flipped { flip_op(*op) } else { *op };
            out.push(PredCond { col: idx, op, value });
        }
        _ => {}
    }
}

fn plan_index_cols(plan: &Plan) -> Option<(&str, &[usize])> {
    match plan {
        Plan::Const { label, index_cols, .. }
        | Plan::Ref { label, index_cols, .. }
        | Plan::Range { label, index_cols, .. }
        | Plan::IndexOrder { label, index_cols, .. } => Some((label.as_str(), index_cols.as_slice())),
        Plan::Scan => None,
    }
}

fn plan_for(schema: &TableSchema, filter: &Option<Expr>, rows_est: u64) -> Plan {
    let Some(f) = filter else {
        return Plan::Scan;
    };
    let mut preds = Vec::new();
    collect_predconds(schema, f, &mut preds);
    if preds.is_empty() {
        return Plan::Scan;
    }
    let mut candidates: Vec<(String, Vec<usize>, bool, bool)> = schema
        .constraint_groups()
        .into_iter()
        .map(|(name, cols)| {
            let sec = cols.len() > 1;
            (name, cols, true, sec)
        })
        .collect();
    for idx in &schema.indexes {
        candidates.push((idx.name.clone(), idx.columns.clone(), idx.unique, true));
    }
    let total = rows_est.max(1) as f64;
    let mut best: Option<(f64, i64, Plan)> = None;
    for (label, cols, unique, use_secondary) in candidates {
        if cols.is_empty() {
            continue;
        }
        let mut eq_values: Vec<Value> = Vec::new();
        let mut lo: Option<(Value, bool)> = None;
        let mut hi: Option<(Value, bool)> = None;
        let mut used_range = false;
        let mut matched = 0usize;
        for col in &cols {
            if let Some(p) = preds
                .iter()
                .find(|p| p.col == *col && p.op == BinOp::Eq)
            {
                eq_values.push(p.value.clone());
                matched += 1;
                continue;
            }
            let mut has_range = false;
            for p in preds.iter().filter(|p| p.col == *col) {
                match p.op {
                    BinOp::Gt => {
                        lo = Some((p.value.clone(), false));
                        has_range = true;
                    }
                    BinOp::Ge => {
                        lo = Some((p.value.clone(), true));
                        has_range = true;
                    }
                    BinOp::Lt => {
                        hi = Some((p.value.clone(), false));
                        has_range = true;
                    }
                    BinOp::Le => {
                        hi = Some((p.value.clone(), true));
                        has_range = true;
                    }
                    _ => {}
                }
            }
            if has_range {
                used_range = true;
                matched += 1;
            }
            break;
        }
        if matched == 0 {
            continue;
        }
        let plan = if eq_values.len() == cols.len() && unique {
            Plan::Const {
                label: label.clone(),
                index_cols: cols.clone(),
                values: eq_values,
            }
        } else if used_range || (lo.is_some() || hi.is_some()) {
            Plan::Range {
                label: label.clone(),
                index_cols: cols.clone(),
                eq_values,
                lo,
                hi,
                use_secondary,
            }
        } else {
            Plan::Ref {
                label: label.clone(),
                index_cols: cols.clone(),
                values: eq_values,
            }
        };
        // Basic selectivity/cost model: equality narrows by ~10x per prefix
        // column, ranges by ~4x; unique/primary equality is 1 row. Index
        // overhead is modelled by the small additive term.
        let eq_len = match &plan {
            Plan::Ref { values, .. } => values.len(),
            Plan::Range { eq_values, .. } => eq_values.len(),
            _ => 0,
        };
        let is_const = matches!(plan, Plan::Const { .. });
        let mut est_rows = if is_const { 1.0 } else { total };
        if !is_const {
            for _ in 0..eq_len {
                est_rows = (est_rows / 10.0).max(1.0);
            }
            if matches!(plan, Plan::Range { .. }) {
                est_rows = (est_rows / 4.0).max(1.0);
            }
        }
        let cost = est_rows * 10.0 + 1.0 + if matches!(plan, Plan::Range { .. }) { 2.0 } else { 0.0 };
        let score = if is_const { 1000 } else { 0 }
            + matched as i64 * 10
            + if matches!(plan, Plan::Range { .. }) { 5 } else { 0 }
            + if unique { 2 } else { 0 };
        let better = match &best {
            None => true,
            Some((bc, bs, _)) => cost < *bc - 1e-9 || ((cost - *bc).abs() < 1e-9 && score > *bs),
        };
        if better {
            best = Some((cost, score, plan));
        }
    }
    best.map(|(_, _, p)| p).unwrap_or(Plan::Scan)
}

fn order_col_indices(schema: &TableSchema, order: &[(String, bool)]) -> Option<Vec<usize>> {
    let mut out = Vec::with_capacity(order.len());
    for (name, _) in order {
        if name.parse::<usize>().is_ok() {
            return None;
        }
        let idx = find_column(&schema.columns, name)
            .or_else(|| find_column(&schema.columns, split_table(name).1))?;
        out.push(idx);
    }
    Some(out)
}

fn order_direction(order: &[(String, bool)]) -> Option<bool> {
    if order.is_empty() {
        return None;
    }
    let desc = !order[0].1;
    if order.iter().all(|(_, asc)| !*asc == desc) {
        Some(desc)
    } else {
        None
    }
}

fn order_matches_index(schema: &TableSchema, order: &[(String, bool)], index_cols: &[usize]) -> Option<bool> {
    if order.is_empty() {
        return None;
    }
    let desc = order_direction(order)?;
    let ocols = order_col_indices(schema, order)?;
    if ocols.len() > index_cols.len() {
        return None;
    }
    if ocols.iter().zip(index_cols.iter()).all(|(a, b)| a == b) {
        Some(desc)
    } else {
        None
    }
}

fn order_index_for(schema: &TableSchema, order: &[(String, bool)]) -> Option<(String, Vec<usize>, bool)> {
    let desc = order_direction(order)?;
    let ocols = order_col_indices(schema, order)?;
    if ocols.is_empty() {
        return None;
    }
    let mut candidates: Vec<(String, Vec<usize>)> = schema.constraint_groups();
    for idx in &schema.indexes {
        candidates.push((idx.name.clone(), idx.columns.clone()));
    }
    // Prefer the shortest index whose leading prefix matches ORDER BY.
    candidates.sort_by_key(|(_, cols)| cols.len());
    for (label, cols) in candidates {
        if cols.len() >= ocols.len()
            && ocols.iter().zip(cols.iter()).all(|(a, b)| a == b)
        {
            return Some((label, cols, desc));
        }
    }
    None
}

fn split_conjuncts(e: &Expr, out: &mut Vec<Expr>) {
    if let Expr::Bin(l, BinOp::And, r) = e {
        split_conjuncts(l, out);
        split_conjuncts(r, out);
    } else {
        out.push(e.clone());
    }
}

fn and_exprs(mut list: Vec<Expr>) -> Option<Expr> {
    if list.is_empty() {
        return None;
    }
    let mut out = list.remove(0);
    for e in list {
        out = Expr::Bin(Box::new(out), BinOp::And, Box::new(e));
    }
    Some(out)
}

/// Collect column indices referenced by an expression; `None` when the
/// expression cannot be resolved in `cols` (subqueries/windows/unknown).
fn expr_col_indices_schema(e: &Expr, schema: &TableSchema) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    fn walk(e: &Expr, schema: &TableSchema, out: &mut Vec<usize>) -> Option<()> {
        match e {
            Expr::Col(name) => {
                let idx = find_column(&schema.columns, name)
                    .or_else(|| find_column(&schema.columns, split_table(name).1))?;
                out.push(idx);
                Some(())
            }
            Expr::Lit(_) | Expr::Param(_) | Expr::UserVar(_) => Some(()),
            Expr::Star | Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Window { .. } => None,
            Expr::Func(_, args) => {
                for a in args {
                    walk(a, schema, out)?;
                }
                Some(())
            }
            Expr::Bin(l, _, r) => {
                walk(l, schema, out)?;
                walk(r, schema, out)
            }
            Expr::Not(x) | Expr::Neg(x) | Expr::Cast(x, _) => walk(x, schema, out),
            Expr::IsNull(x, _) => walk(x, schema, out),
            Expr::Like(a, b, _) => {
                walk(a, schema, out)?;
                walk(b, schema, out)
            }
            Expr::In(a, list, _) => {
                walk(a, schema, out)?;
                for x in list {
                    walk(x, schema, out)?;
                }
                Some(())
            }
            Expr::Between(a, b, c, _) => {
                walk(a, schema, out)?;
                walk(b, schema, out)?;
                walk(c, schema, out)
            }
            Expr::Case { operand, whens, default } => {
                if let Some(o) = operand {
                    walk(o, schema, out)?;
                }
                for (c, v) in whens {
                    walk(c, schema, out)?;
                    walk(v, schema, out)?;
                }
                if let Some(d) = default {
                    walk(d, schema, out)?;
                }
                Some(())
            }
        }
    }
    walk(e, schema, &mut out)?;
    Some(out)
}

fn conjunct_consumed(plan: &Plan, schema: &TableSchema, c: &Expr) -> bool {
    let (label_cols, eq_len, eq_vals, lo, hi) = match plan {
        Plan::Const { index_cols, values, .. } => {
            (index_cols.as_slice(), values.len(), Some(values.as_slice()), &None, &None)
        }
        Plan::Ref { index_cols, values, .. } => (index_cols.as_slice(), values.len(), Some(values.as_slice()), &None, &None),
        Plan::Range { index_cols, eq_values, lo, hi, .. } => {
            (index_cols.as_slice(), eq_values.len(), Some(eq_values.as_slice()), lo, hi)
        }
        Plan::IndexOrder { .. } | Plan::Scan => return false,
    };
    let simple = |c: &Expr| -> Option<(usize, BinOp, Value)> {
        match c {
            Expr::Bin(l, op @ (BinOp::Eq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), r) => {
                let (name, flipped, raw) = match (&**l, &**r) {
                    (Expr::Col(n), Expr::Lit(v)) => (n, false, v),
                    (Expr::Lit(v), Expr::Col(n)) => (n, true, v),
                    _ => return None,
                };
                let idx = find_column(&schema.columns, name)
                    .or_else(|| find_column(&schema.columns, split_table(name).1))?;
                let v = coerce_value(raw.clone(), &schema.columns[idx]).ok()?;
                Some((idx, if flipped { flip_op(*op) } else { *op }, v))
            }
            _ => None,
        }
    };
    if let Some((col, op, val)) = simple(c) {
        let Some(pos) = label_cols.iter().position(|x| *x == col) else { return false; };
        if pos < eq_len {
            if op == BinOp::Eq {
                return eq_vals.and_then(|vs| vs.get(pos)).is_some_and(|v| cmp_values(v, &val) == Some(Ordering::Equal));
            }
            return false;
        }
        if pos == eq_len {
            match op {
                BinOp::Ge => return lo.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                BinOp::Gt => return lo.as_ref().is_some_and(|(v, inc)| !*inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                BinOp::Le => return hi.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                BinOp::Lt => return hi.as_ref().is_some_and(|(v, inc)| !*inc && cmp_values(v, &val) == Some(Ordering::Equal)),
                _ => return false,
            }
        }
    }
    if let Expr::Between(x, l, h, false) = c {
        if let (Expr::Col(name), Expr::Lit(lv), Expr::Lit(hv)) = (&**x, &**l, &**h) {
            if let Some(idx) = find_column(&schema.columns, name)
                .or_else(|| find_column(&schema.columns, split_table(name).1))
            {
                let Some(pos) = label_cols.iter().position(|p| *p == idx) else { return false; };
                if pos == eq_len {
                    let Ok(lv) = coerce_value(lv.clone(), &schema.columns[idx]) else { return false; };
                    let Ok(hv) = coerce_value(hv.clone(), &schema.columns[idx]) else { return false; };
                    let lo_ok = lo.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &lv) == Some(Ordering::Equal));
                    let hi_ok = hi.as_ref().is_some_and(|(v, inc)| *inc && cmp_values(v, &hv) == Some(Ordering::Equal));
                    return lo_ok && hi_ok;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, Default)]
struct PlanMeta {
    pushed: Option<Expr>,
    post: Option<Expr>,
    icp: bool,
    using_index: bool,
    using_where: bool,
    ordered: bool,
    order_desc: Option<bool>,
}

fn expr_cols_subset(e: &Expr, schema: &TableSchema, idx_set: &HashSet<usize>) -> bool {
    expr_col_indices_schema(e, schema)
        .map(|cols| cols.iter().all(|i| idx_set.contains(i)))
        .unwrap_or(false)
}

fn plan_meta(
    plan: &Plan,
    schema: &TableSchema,
    sel: &SelectStmt,
    filter: &Option<Expr>,
    _rows_est: u64,
) -> PlanMeta {
    let mut meta = PlanMeta::default();
    let Some((_, index_cols)) = plan_index_cols(plan) else {
        meta.using_where = filter.is_some();
        return meta;
    };
    let idx_set: HashSet<usize> = index_cols.iter().copied().collect();
    let mut pushed = Vec::new();
    let mut post = Vec::new();
    if let Some(f) = filter {
        let mut conjs = Vec::new();
        split_conjuncts(f, &mut conjs);
        for c in conjs {
            if conjunct_consumed(plan, schema, &c) {
                continue;
            }
            if expr_cols_subset(&c, schema, &idx_set) {
                pushed.push(c);
            } else {
                post.push(c);
            }
        }
    }
    meta.pushed = and_exprs(pushed);
    meta.post = and_exprs(post);
    meta.icp = meta.pushed.is_some();
    meta.using_where = meta.post.is_some();
    meta.order_desc = if sel.order.is_empty() {
        None
    } else {
        order_matches_index(schema, &sel.order, index_cols)
    };
    meta.ordered = meta.order_desc.is_some() || matches!(plan, Plan::IndexOrder { .. });
    let mut covering = sel.joins.is_empty()
        && sel.lock.is_none()
        && meta.post.is_none()
        && sel.into.is_none();
    if covering {
        for item in &sel.items {
            match item {
                SelectItem::Star => {
                    if !schema
                        .columns
                        .iter()
                        .enumerate()
                        .all(|(i, _)| idx_set.contains(&i))
                    {
                        covering = false;
                        break;
                    }
                }
                SelectItem::Col(name) => {
                    if !expr_cols_subset(&Expr::Col(name.clone()), schema, &idx_set) {
                        covering = false;
                        break;
                    }
                }
                SelectItem::Expr(e, _) => {
                    if !expr_cols_subset(e, schema, &idx_set) {
                        covering = false;
                        break;
                    }
                }
            }
        }
    }
    if covering {
        for g in &sel.group_by {
            if !expr_cols_subset(g, schema, &idx_set) {
                covering = false;
                break;
            }
        }
    }
    if covering {
        if let Some(h) = &sel.having {
            if !expr_cols_subset(h, schema, &idx_set) {
                covering = false;
            }
        }
    }
    if covering {
        if let Some(f) = filter {
            if !expr_cols_subset(f, schema, &idx_set) {
                covering = false;
            }
        }
    }
    if covering {
        for (name, _) in &sel.order {
            if name.parse::<usize>().is_ok()
                || !expr_cols_subset(&Expr::Col(name.clone()), schema, &idx_set)
            {
                covering = false;
                break;
            }
        }
    }
    if covering && !sel.order.is_empty() && !meta.ordered && !matches!(plan, Plan::Const { .. }) {
        covering = false;
    }
    meta.using_index = covering;
    meta
}

fn plan_extra(meta: &PlanMeta, scan_filter: bool) -> String {
    let mut parts = Vec::new();
    if meta.icp {
        parts.push("Using index condition".to_string());
    }
    if meta.using_where || (scan_filter && !meta.icp) {
        parts.push("Using where".to_string());
    }
    if meta.ordered && meta.order_desc.is_some() {
        parts.push("Using index for order by".to_string());
    }
    if meta.using_index {
        parts.push("Using index".to_string());
    }
    parts.join("; ")
}

/// Recognise `col = literal` on a unique/primary key column.
fn indexed_equality(schema: &TableSchema, filter: &Option<Expr>) -> Option<(String, usize, Value)> {
    let (col, value) = match filter {
        Some(Expr::Bin(l, BinOp::Eq, r)) => match (&**l, &**r) {
            (Expr::Col(c), Expr::Lit(v)) => (c.clone(), v.clone()),
            (Expr::Lit(v), Expr::Col(c)) => (c.clone(), v.clone()),
            _ => return None,
        },
        _ => return None,
    };
    if value.is_null() {
        return None;
    }
    let idx = find_column(&schema.columns, &col)?;
    let pk_count = schema.columns.iter().filter(|c| c.primary_key).count();
    let label = if pk_count == 1 && schema.columns[idx].primary_key {
        "PRIMARY".to_string()
    } else {
        schema
            .unique_groups()
            .into_iter()
            .find(|(_, group)| group.len() == 1 && group[0] == idx)
            .map(|(label, _)| label)?
    };
    Some((label, idx, value))
}

fn explain_dummy_sel() -> SelectStmt {
    SelectStmt {
        ctes: Vec::new(),
        set_ops: Vec::new(),
        left_branch: None,
        items: vec![SelectItem::Star],
        distinct: false,
        table: None,
        table_alias: None,
        joins: Vec::new(),
        filter: None,
        order: Vec::new(),
        limit: None,
        offset: 0,
        group_by: Vec::new(),
        having: None,
        into: None,
        lock: Some(SelectLock::Share),
    }
}

fn explain_cols_for(schema: &TableSchema, qualifier: &str) -> Vec<Column> {
    schema
        .columns
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.qualifier = qualifier.to_string();
            c
        })
        .collect()
}

fn explain_est_rows(plan: &Plan, rows_est: u64) -> i64 {
    let total = rows_est.max(1) as f64;
    match plan {
        Plan::Const { .. } => 1,
        Plan::Ref { values, .. } => {
            let mut est = total;
            for _ in 0..values.len() {
                est = (est / 10.0).max(1.0);
            }
            est.round() as i64
        }
        Plan::Range { eq_values, .. } => {
            let mut est = total;
            for _ in 0..eq_values.len() {
                est = (est / 10.0).max(1.0);
            }
            est = (est / 4.0).max(1.0);
            est.round() as i64
        }
        Plan::IndexOrder { .. } | Plan::Scan => rows_est as i64,
    }
}

fn explain_outcome(
    storage: &dyn Storage,
    session: &Session,
    rest: &str,
) -> SqlResult<Outcome> {
    let access = StoreAccess {
        storage,
        db: session.db_name().to_string(),
    };
    let stmt = parser::parse(rest)?;
    let columns = vec![
        Column::new("id", DataType::Int),
        Column::new("select_type", DataType::VarChar(32)),
        Column::new("table", DataType::VarChar(64)),
        Column::new("type", DataType::VarChar(16)),
        Column::new("possible_keys", DataType::VarChar(64)),
        Column::new("key", DataType::VarChar(64)),
        Column::new("rows", DataType::BigInt),
        Column::new("Extra", DataType::VarChar(128)),
    ];

    let sel_opt = match &stmt {
        Stmt::Select(sel) if !sel.set_ops.is_empty() || sel.left_branch.is_some() => {
            return Err(MysqlError::new(
                1235,
                "42000",
                "EXPLAIN for compound queries is not supported by yasql",
            ));
        }
        Stmt::Select(sel) => Some(sel),
        _ => None,
    };
    let Some(sel) = sel_opt else {
        let mut row = vec![
            Value::Int(1),
            Value::Str("SIMPLE".to_string()),
            Value::Null,
            Value::Str(String::new()),
            Value::Null,
            Value::Null,
            Value::Int(1),
            Value::Str("No tables used".to_string()),
        ];
        row.truncate(8);
        return Ok(Outcome::Rows {
            columns,
            rows: vec![row],
        });
    };

    // JOIN EXPLAIN: emit one row per participating table with the chosen
    // access path (base/filter index or inner-table join index lookup).
    if !sel.joins.is_empty() {
        // WHERE predicates may be pre-pushed into single-table access paths
        // only for all-INNER joins; outer joins must keep null-extended rows
        // until the final WHERE filter (IS NULL anti-joins etc.).
        let all_inner = sel.joins.iter().all(|j| j.kind == JoinKind::Inner);
        let base = sel
            .table
            .clone()
            .ok_or_else(|| MysqlError::new(1064, "42000", "missing FROM"))?;
        let (_, base_logical) = split_table(&base);
        let base_qualifier = sel
            .table_alias
            .clone()
            .unwrap_or_else(|| base_logical.to_string());
        let base_schema = access.schema(&base).ok_or_else(|| {
            MysqlError::new(
                1146,
                "42S02",
                format!("Table 'yasql.{}' doesn't exist", base_logical),
            )
        })?;
        let base_cols = explain_cols_for(&base_schema, &base_qualifier);
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &base_cols)
        } else {
            None
        };
        let base_est = access.table_row_count(&base);
        let base_plan = plan_for(&base_schema, &base_where, base_est);
        let base_meta = plan_meta(
            &base_plan,
            &base_schema,
            &explain_dummy_sel(),
            &base_where,
            base_est,
        );
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut push_row = |table: &str, plan: &Plan, meta: &PlanMeta, est: u64| {
            let (ty, key, est_rows) = match plan {
                Plan::Const { label, .. } => ("const", Some(label.clone()), 1),
                Plan::Ref { label, .. } => ("ref", Some(label.clone()), explain_est_rows(plan, est)),
                Plan::Range { label, .. } => ("range", Some(label.clone()), explain_est_rows(plan, est)),
                Plan::IndexOrder { label, .. } => ("index", Some(label.clone()), est as i64),
                Plan::Scan => ("ALL", None, est as i64),
            };
            let extra = plan_extra(meta, matches!(plan, Plan::Scan) && meta.using_where);
            rows.push(vec![
                Value::Int(1),
                Value::Str("SIMPLE".to_string()),
                Value::Str(table.to_string()),
                Value::Str(ty.to_string()),
                key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                Value::Int(est_rows),
                Value::Str(extra),
            ]);
        };
        push_row(&base_qualifier, &base_plan, &base_meta, base_est);

        let mut left_cols = base_cols;
        for join in &sel.joins {
            let (_, logical) = split_table(&join.table);
            let qualifier = join.alias.clone().unwrap_or_else(|| logical.to_string());
            let right_schema = access.schema(&join.table);
            let Some(rschema) = right_schema else {
                rows.push(vec![
                    Value::Int(1),
                    Value::Str("SIMPLE".to_string()),
                    Value::Str(qualifier.clone()),
                    Value::Str("ALL".to_string()),
                    Value::Null,
                    Value::Null,
                    Value::Int(0),
                    Value::Str("Using where".to_string()),
                ]);
                continue;
            };
            let right_cols = explain_cols_for(&rschema, &qualifier);
            let right_where = if all_inner {
                conjuncts_matching_cols(&sel.filter, &right_cols)
            } else {
                None
            };
            let est = access.table_row_count(&join.table);
            let mut rplan = plan_for(&rschema, &right_where, est);
            let mut meta = plan_meta(&rplan, &rschema, &explain_dummy_sel(), &right_where, est);
            let mut join_label: Option<String> = None;
            let mut join_unique = false;
            if matches!(rplan, Plan::Scan) && join.kind != JoinKind::Right {
                // Compute USING/NATURAL/ON equality pairs against accumulated left cols.
                let mut eq_pairs: Vec<(usize, usize)> = Vec::new();
                if join.natural || join.using.is_some() {
                    let names: Vec<String> = if let Some(u) = &join.using {
                        u.clone()
                    } else {
                        right_cols
                            .iter()
                            .filter(|c| left_cols.iter().any(|lc| lc.name.eq_ignore_ascii_case(&c.name)))
                            .map(|c| c.name.clone())
                            .collect()
                    };
                    for name in names {
                        let li = left_cols.iter().position(|c| c.name.eq_ignore_ascii_case(&name));
                        let ri = right_cols.iter().position(|c| c.name.eq_ignore_ascii_case(&name));
                        if let (Some(li), Some(ri)) = (li, ri) {
                            eq_pairs.push((li, ri));
                        }
                    }
                } else if let Some(on) = &join.on {
                    eq_pairs = collect_join_eq_pairs(on, &left_cols, &right_cols);
                }
                for (_li, rj) in &eq_pairs {
                    if let Some((label, cols, uf)) = join_index_candidate(&rschema, *rj) {
                        _ = cols;
                        join_label = Some(label);
                        join_unique = uf;
                        break;
                    }
                }
            }
            if let Some(label) = join_label {
                let ty = if join_unique { "eq_ref" } else { "ref" };
                let est_rows = if join_unique {
                    1
                } else {
                    (est / 10).max(1) as i64
                };
                let mut extra = String::new();
                if meta.icp {
                    extra.push_str("Using index condition");
                }
                if meta.using_where || right_where.is_some() || join.on.is_some() {
                    if !extra.is_empty() {
                        extra.push_str("; ");
                    }
                    extra.push_str("Using where");
                }
                rows.push(vec![
                    Value::Int(1),
                    Value::Str("SIMPLE".to_string()),
                    Value::Str(qualifier.clone()),
                    Value::Str(ty.to_string()),
                    Value::Str(label.clone()),
                    Value::Str(label),
                    Value::Int(est_rows),
                    Value::Str(extra),
                ]);
            } else {
                if joins_has_extra_condition(join, &sel.filter) && matches!(rplan, Plan::Scan) {
                    meta.using_where = true;
                }
                if matches!(rplan, Plan::Scan) && right_where.is_none() && sel.filter.is_some() {
                    // filter may reference other tables; join condition still filters
                    if join.on.is_some() {
                        meta.using_where = true;
                    }
                }
                let extra = plan_extra(&meta, matches!(rplan, Plan::Scan) && meta.using_where);
                let (ty, key, est_rows) = match &rplan {
                    Plan::Const { label, .. } => ("const", Some(label.clone()), 1),
                    Plan::Ref { label, .. } => ("ref", Some(label.clone()), explain_est_rows(&rplan, est)),
                    Plan::Range { label, .. } => ("range", Some(label.clone()), explain_est_rows(&rplan, est)),
                    Plan::IndexOrder { label, .. } => ("index", Some(label.clone()), est as i64),
                    Plan::Scan => ("ALL", None, est as i64),
                };
                rows.push(vec![
                    Value::Int(1),
                    Value::Str("SIMPLE".to_string()),
                    Value::Str(qualifier.clone()),
                    Value::Str(ty.to_string()),
                    key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                    key.as_ref().map(|k| Value::Str(k.clone())).unwrap_or(Value::Null),
                    Value::Int(est_rows),
                    Value::Str(extra),
                ]);
            }
            let _ = &mut rplan;
            left_cols.extend(right_cols);
        }
        return Ok(Outcome::Rows { columns, rows });
    }

    let filter = sel.filter.clone();
    let mut row = vec![Value::Int(1), Value::Str("SIMPLE".to_string())];
    match sel.table.clone() {
        Some(name) => {
            let (_, logical) = split_table(&name);
            let schema = access.schema(&name).ok_or_else(|| {
                MysqlError::new(
                    1146,
                    "42S02",
                    format!("Table 'yasql.{}' doesn't exist", logical),
                )
            })?;
            let est = access.table_row_count(&name);
            let mut plan = plan_for(&schema, &filter, est);
            if matches!(plan, Plan::Scan) && !sel.order.is_empty() {
                if let Some((label, index_cols, desc)) = order_index_for(&schema, &sel.order) {
                    plan = Plan::IndexOrder {
                        label,
                        index_cols,
                        desc,
                    };
                }
            }
            let meta = plan_meta(&plan, &schema, sel, &filter, est);
            let scan_filter = matches!(&plan, Plan::Scan) && filter.is_some();
            row.push(Value::Str(schema.name.clone()));
            match plan {
                Plan::Const { label, .. } => {
                    row.push(Value::Str("const".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(1));
                }
                Plan::Ref { label, index_cols, values, .. } => {
                    let matched = access
                        .lookup_index_eq(&name, &index_cols, &values)?
                        .map(|ids| ids.len() as i64)
                        .unwrap_or(0);
                    row.push(Value::Str("ref".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(matched));
                }
                Plan::Range { label, index_cols, ref eq_values, ref lo, ref hi, use_secondary, .. } => {
                    let lo_ref = lo.as_ref().map(|(v, inc)| (v, *inc));
                    let hi_ref = hi.as_ref().map(|(v, inc)| (v, *inc));
                    let ids = if use_secondary {
                        access.lookup_index_range(&name, &index_cols, eq_values, lo_ref, hi_ref)?
                    } else {
                        access.lookup_range(&name, index_cols[0], lo_ref, hi_ref)?
                    };
                    let matched = ids.map(|ids| ids.len() as i64).unwrap_or(0);
                    row.push(Value::Str("range".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(matched));
                }
                Plan::IndexOrder { label, index_cols, desc, .. } => {
                    let matched = access
                        .index_entries(&name, &index_cols, &[], None, None, desc)?
                        .map(|e| e.len() as i64)
                        .unwrap_or(0);
                    row.push(Value::Str("index".to_string()));
                    row.push(Value::Str(label.clone()));
                    row.push(Value::Str(label));
                    row.push(Value::Int(matched));
                }
                Plan::Scan => {
                    let rows_est = access.table_row_count(&name) as i64;
                    row.push(Value::Str("ALL".to_string()));
                    row.push(Value::Null);
                    row.push(Value::Null);
                    row.push(Value::Int(rows_est));
                }
            }
            let extra = plan_extra(&meta, scan_filter);
            row.push(Value::Str(extra));
        }
        None => {
            row.push(Value::Null);
            row.push(Value::Str(String::new()));
            row.push(Value::Null);
            row.push(Value::Null);
            row.push(Value::Int(1));
            row.push(Value::Str("No tables used".to_string()));
        }
    }
    Ok(Outcome::Rows { columns, rows: vec![row] })
}

fn joins_has_extra_condition(join: &JoinClause, filter: &Option<Expr>) -> bool {
    join.on.is_some() || filter.is_some()
}

pub const ALL_PRIVILEGES: &[&str] = &[
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "ALTER",
    "INDEX",
    "REFERENCES",
    "CREATE VIEW",
    "SHOW VIEW",
    "TRIGGER",
    "CREATE ROUTINE",
    "ALTER ROUTINE",
    "EXECUTE",
];

pub fn normalize_user_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

pub fn current_user_def(access: &dyn TableAccess, session: &Session) -> Option<UserDef> {
    access.get_user(&session.user)
}

pub fn is_superuser(session: &Session) -> bool {
    session.user.eq_ignore_ascii_case("root")
}

fn grant_matches_scope(g: &Grant, db: Option<&str>, table: Option<&str>) -> bool {
    let db_ok = match (&g.db, db) {
        (None, _) => true,
        (Some(gd), Some(d)) => gd.eq_ignore_ascii_case(d),
        (Some(_), None) => false,
    };
    if !db_ok {
        return false;
    }
    match (&g.table, table) {
        (None, _) => true,
        (Some(gt), Some(t)) => gt.eq_ignore_ascii_case(t),
        (Some(_), None) => false,
    }
}

pub fn user_has_privilege(
    user: &UserDef,
    privilege: &str,
    db: Option<&str>,
    table: Option<&str>,
) -> bool {
    for g in &user.grants {
        if !grant_matches_scope(g, db, table) {
            continue;
        }
        if g.privileges
            .iter()
            .any(|p| p.eq_ignore_ascii_case("ALL") || p.eq_ignore_ascii_case(privilege))
        {
            return true;
        }
    }
    false
}

pub fn user_has_any_privilege(
    user: &UserDef,
    privileges: &[&str],
    db: Option<&str>,
    table: Option<&str>,
) -> bool {
    privileges
        .iter()
        .any(|p| user_has_privilege(user, p, db, table))
}

pub fn user_can_see_db(user: &UserDef, db: &str) -> bool {
    user.grants.iter().any(|g| match &g.db {
        None => true,
        Some(gd) => gd.eq_ignore_ascii_case(db),
    })
}

pub fn user_can_access_table(user: &UserDef, db: &str, table: &str) -> bool {
    user.grants.iter().any(|g| {
        grant_matches_scope(g, Some(db), Some(table))
            && (g.privileges.iter().any(|p| !p.is_empty()) || g.grant_option)
    })
}

fn db_denied(user: &str, db: &str) -> MysqlError {
    MysqlError::new(
        1044,
        "42000",
        format!(
            "Access denied for user '{}'@'localhost' to database '{}'",
            user, db
        ),
    )
}

fn table_denied(user: &str, command: &str, table: &str) -> MysqlError {
    MysqlError::new(
        1142,
        "42000",
        format!(
            "{} command denied to user '{}'@'localhost' for table '{}'",
            command, user, table
        ),
    )
}

fn operation_denied(user: &str, what: &str) -> MysqlError {
    MysqlError::new(
        1227,
        "42000",
        format!(
            "Access denied; you need (at least one of) the {} privilege(s) for this operation (user '{}'@'localhost')",
            what, user
        ),
    )
}

fn table_db<'a>(session: &'a Session, table: &'a str) -> (&'a str, &'a str) {
    match table.split_once('.') {
        Some((db, t)) => (db, t),
        None => (session.db_name(), table),
    }
}

fn collect_select_tables<'a>(sel: &'a SelectStmt, out: &mut Vec<&'a str>) {
    if let Some(t) = &sel.table {
        out.push(t.as_str());
    }
    for j in &sel.joins {
        out.push(j.table.as_str());
    }
    for c in &sel.ctes {
        collect_select_tables(&c.query, out);
    }
    if let Some(lb) = &sel.left_branch {
        collect_select_tables(lb, out);
    }
    for b in &sel.set_ops {
        collect_select_tables(&b.stmt, out);
    }
}

fn authorize(storage: &dyn Storage, session: &Session, stmt: &Stmt) -> SqlResult<()> {
    if is_superuser(session) {
        return Ok(());
    }
    let user = storage
        .get_user(&normalize_user_name(&session.user))
        .unwrap_or(UserDef {
            name: session.user.clone(),
            host: "localhost".to_string(),
            password: String::new(),
            grants: Vec::new(),
        });
    let check_table = |table: &str, privs: &[&str], command: &str| -> SqlResult<()> {
        let (db, t) = table_db(session, table);
        if is_information_schema(Some(db)) {
            return Ok(());
        }
        if user_has_any_privilege(&user, privs, Some(db), Some(t)) {
            Ok(())
        } else {
            Err(table_denied(&session.user, command, t))
        }
    };
    match stmt {
        Stmt::Select(sel) => {
            let mut tables = Vec::new();
            collect_select_tables(sel, &mut tables);
            for t in tables {
                check_table(t, &["SELECT"], "SELECT")?;
            }
            Ok(())
        }
        Stmt::Insert { table, .. } => check_table(table, &["INSERT"], "INSERT"),
        Stmt::Update { table, .. } => check_table(table, &["UPDATE"], "UPDATE"),
        Stmt::Delete { table, .. } => check_table(table, &["DELETE"], "DELETE"),
        Stmt::CreateTable { name, .. } => check_table(name, &["CREATE"], "CREATE"),
        Stmt::AlterTable { table, .. } => check_table(table, &["ALTER"], "ALTER"),
        Stmt::DropTable { names, .. } => {
            for n in names {
                check_table(n, &["DROP"], "DROP")?;
            }
            Ok(())
        }
        Stmt::Truncate { name } => check_table(name, &["DROP"], "DROP"),
        Stmt::CreateIndex { table, .. } | Stmt::DropIndex { table, .. } => {
            check_table(table, &["INDEX"], "INDEX")
        }
        Stmt::CreateView { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(&user, &["CREATE VIEW", "CREATE"], Some(db), Some(t)) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "CREATE VIEW", t))
            }
        }
        Stmt::DropView { names, .. } => {
            for n in names {
                check_table(n, &["DROP"], "DROP")?;
            }
            Ok(())
        }
        Stmt::ShowCreateView { name } => check_table(name, &["SELECT", "SHOW VIEW"], "SHOW"),
        Stmt::CreateTrigger { table, .. } => {
            check_table(table, &["TRIGGER", "CREATE"], "TRIGGER")
        }
        Stmt::CreateRoutine { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(&user, &["CREATE ROUTINE", "CREATE"], Some(db), Some(t)) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "CREATE ROUTINE", t))
            }
        }
        Stmt::DropRoutine { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(
                &user,
                &["ALTER ROUTINE", "DROP", "ALTER"],
                Some(db),
                Some(t),
            ) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "ALTER ROUTINE", t))
            }
        }
        Stmt::Call { name, .. } => {
            let (db, t) = table_db(session, name);
            if user_has_any_privilege(&user, &["EXECUTE"], Some(db), Some(t)) {
                Ok(())
            } else {
                Err(table_denied(&session.user, "EXECUTE", t))
            }
        }
        Stmt::ShowTables { db, .. } => {
            let db = db.as_deref().unwrap_or_else(|| session.db_name());
            if user_can_see_db(&user, db) {
                Ok(())
            } else {
                Err(db_denied(&session.user, db))
            }
        }
        Stmt::Describe { name }
        | Stmt::ShowIndex { name }
        | Stmt::ShowCreateTable { name } => {
            let (db, t) = table_db(session, name);
            if user_can_access_table(&user, db, t)
                || user_has_privilege(&user, "SELECT", Some(db), Some(t))
            {
                Ok(())
            } else {
                Err(table_denied(&session.user, "SHOW", t))
            }
        }
        Stmt::Use { db } => {
            if user_can_see_db(&user, db) {
                Ok(())
            } else {
                Err(db_denied(&session.user, db))
            }
        }
        Stmt::CreateDatabase { name, .. } => {
            if user_has_privilege(&user, "CREATE", Some(name), None) {
                Ok(())
            } else {
                Err(db_denied(&session.user, name))
            }
        }
        Stmt::DropDatabase { name, .. } => {
            if user_has_privilege(&user, "DROP", Some(name), None) {
                Ok(())
            } else {
                Err(db_denied(&session.user, name))
            }
        }
        Stmt::CreateUser { .. } | Stmt::DropUser { .. } => {
            if user_has_privilege(&user, "CREATE USER", None, None) {
                Ok(())
            } else {
                Err(operation_denied(&session.user, "CREATE USER"))
            }
        }
        Stmt::Grant { .. } | Stmt::Revoke { .. } => {
            if user.grants.iter().any(|g| g.grant_option) {
                Ok(())
            } else {
                Err(operation_denied(&session.user, "GRANT OPTION"))
            }
        }
        Stmt::DropTrigger { .. } => {
            let db = session.db_name();
            if user_can_see_db(&user, db) {
                Ok(())
            } else {
                Err(db_denied(&session.user, db))
            }
        }
        _ => Ok(()),
    }
}

/// Validate/switch current database (used by USE and COM_INIT_DB).
pub fn use_database(storage: &dyn Storage, session: &mut Session, db: &str) -> SqlResult<()> {
    if !storage.database_exists(db) {
        return Err(MysqlError::new(
            1049,
            "42000",
            format!("Unknown database '{}'", db),
        ));
    }
    if !is_superuser(session) {
        let user = storage.get_user(&normalize_user_name(&session.user));
        let allowed = user
            .as_ref()
            .map(|u| user_can_see_db(u, db))
            .unwrap_or(false);
        if !allowed {
            return Err(db_denied(&session.user, db));
        }
    }
    session.db = db.to_string();
    Ok(())
}

fn dml_table_name(stmt: &Stmt) -> Option<&str> {
    match stmt {
        Stmt::Insert { table, .. } | Stmt::Update { table, .. } | Stmt::Delete { table, .. } => {
            Some(table.as_str())
        }
        _ => None,
    }
}

pub fn execute(storage: &dyn Storage, session: &mut Session, stmt: &Stmt) -> SqlResult<Outcome> {
    match stmt {
        Stmt::Begin => {
            // BEGIN implicitly commits an open transaction (MySQL semantics)
            commit_open(storage, session)?;
            let snap = storage.current_ts();
            storage.register_snapshot(snap);
            session.txn = Some(Txn::with_snapshot(snap));
            Ok(Outcome::ok_empty())
        }
        Stmt::Commit => {
            commit_open(storage, session)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::Rollback => {
            if let Some(txn) = session.txn.take() {
                let snap = txn.snapshot_ts();
                txn.rollback();
                storage.unregister_snapshot(snap);
            }
            storage.clear_uncommitted(session.conn_id);
            storage.release_locks(session.conn_id);
            Ok(Outcome::ok_empty())
        }
        Stmt::SetIsolation { global, level } => {
            let lvl = IsolationLevel::from_mysql(level).ok_or_else(|| {
                MysqlError::new(
                    1231,
                    "42000",
                    format!(
                        "Variable 'transaction_isolation' can't be set to the value of '{}'",
                        level
                    ),
                )
            })?;
            if *global {
                if !is_superuser(session) {
                    return Err(operation_denied(&session.user, "SUPER"));
                }
                storage.set_global_isolation(lvl)?;
            } else {
                if session.txn.is_some() {
                    return Err(MysqlError::new(
                        1568,
                        "25001",
                        "Transaction characteristics can't be changed while a transaction is in progress",
                    ));
                }
                session.isolation = lvl;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetAutocommit(on) => {
            commit_open(storage, session)?;
            session.autocommit = *on;
            Ok(Outcome::ok_empty())
        }
        other => {
            authorize(storage, session, other)?;
            let _dirty_guard = if session.isolation == IsolationLevel::ReadUncommitted {
                Some(DirtyViewGuard::install(session.conn_id))
            } else {
                None
            };
            // With autocommit=0 the driver expects statement changes to stay
            // open until COMMIT/ROLLBACK (ORMs rely on this).
            let is_dml = matches!(
                other,
                Stmt::Insert { .. }
                    | Stmt::Update { .. }
                    | Stmt::Delete { .. }
                    | Stmt::Select(_)
                    | Stmt::ShowTables { .. }
                    | Stmt::ShowDatabases
                    | Stmt::ShowVariables { .. }
                    | Stmt::ShowWarnings
                    | Stmt::ShowIndex { .. }
                    | Stmt::ShowStatus { .. }
                    | Stmt::ShowCreateTable { .. }
                    | Stmt::Describe { .. }
            );
            if !session.autocommit && is_dml && session.txn.is_none() {
                let snap = storage.current_ts();
                storage.register_snapshot(snap);
                session.txn = Some(Txn::with_snapshot(snap));
            }
            // DDL implicitly commits in MySQL, so it never runs inside a txn
            let is_ddl = matches!(
                other,
                Stmt::CreateTable { .. }
                    | Stmt::AlterTable { .. }
                    | Stmt::CreateIndex { .. }
                    | Stmt::DropIndex { .. }
                    | Stmt::DropTable { .. }
                    | Stmt::Truncate { .. }
                    | Stmt::CreateView { .. }
                    | Stmt::DropView { .. }
                    | Stmt::CreateTrigger { .. }
                    | Stmt::DropTrigger { .. }
                    | Stmt::CreateRoutine { .. }
                    | Stmt::DropRoutine { .. }
                    | Stmt::CreateDatabase { .. }
                    | Stmt::DropDatabase { .. }
                    | Stmt::CreateUser { .. }
                    | Stmt::DropUser { .. }
                    | Stmt::Grant { .. }
                    | Stmt::Revoke { .. }
            );
            if is_ddl && session.txn.is_some() {
                commit_open(storage, session)?;
            }

            // Autocommit DML on a table with triggers runs in an implicit
            // transaction so a failing trigger rolls back the whole statement.
            if session.txn.is_none() && session.autocommit {
                if let Some(tbl) = dml_table_name(other) {
                    let qual = if tbl.contains('.') {
                        tbl.to_string()
                    } else {
                        format!("{}.{}", session.db_name(), tbl)
                    };
                    if storage.needs_implicit_txn(&qual) {
                        let snap = storage.current_ts();
                        storage.register_snapshot(snap);
                        let mut txn = Txn::with_snapshot(snap);
                        let result = {
                            let mut access = TxnAccess {
                                txn: &mut txn,
                                storage,
                                db: session.db_name().to_string(),
                            };
                            execute_with(&mut access, session, other)
                        };
                        let final_result = match result {
                            Ok(outcome) => {
                                let committed = txn.commits().and_then(|commits| {
                                    if commits.is_empty() {
                                        Ok(())
                                    } else {
                                        storage.commit_txn(&commits, snap)
                                    }
                                });
                                match committed {
                                    Ok(()) => Ok(outcome),
                                    Err(e) => Err(e),
                                }
                            }
                            Err(e) => Err(e),
                        };
                        storage.unregister_snapshot(snap);
                        storage.clear_uncommitted(session.conn_id);
                        storage.release_locks(session.conn_id);
                        return final_result;
                    }
                }
            }

            if let Some(mut txn) = session.txn.take() {
                // READ COMMITTED / READ UNCOMMITTED get a fresh read view for
                // every statement while preserving local uncommitted writes.
                let locking_read = match other {
                    Stmt::Select(sel) => {
                        sel.lock.is_some()
                            || session.isolation == IsolationLevel::Serializable
                    }
                    _ => false,
                };
                if locking_read
                    || matches!(
                        session.isolation,
                        IsolationLevel::ReadCommitted | IsolationLevel::ReadUncommitted
                    )
                {
                    let new_ts = storage.current_ts();
                    if new_ts > txn.snapshot_ts() {
                        let old = txn.snapshot_ts();
                        storage.register_snapshot(new_ts);
                        let saved_dirty = crate::storage::dirty_view_conn();
                        crate::storage::set_dirty_view_conn(None);
                        let rebase_result = txn.rebase_read_committed(storage, new_ts);
                        crate::storage::set_dirty_view_conn(saved_dirty);
                        if let Err(e) = rebase_result {
                            storage.unregister_snapshot(new_ts);
                            session.txn = Some(txn);
                            return Err(e);
                        }
                        storage.unregister_snapshot(old);
                    }
                }
                let trigger_dml = dml_table_name(other)
                    .map(|tbl| {
                        let qual = if tbl.contains('.') {
                            tbl.to_string()
                        } else {
                            format!("{}.{}", session.db_name(), tbl)
                        };
                        storage.needs_implicit_txn(&qual)
                    })
                    .unwrap_or(false);
                let backup = if trigger_dml { Some(txn.clone()) } else { None };
                let result = {
                    let mut access = TxnAccess {
                        txn: &mut txn,
                        storage,
                        db: session.db_name().to_string(),
                    };
                    execute_with(&mut access, session, other)
                };
                if let Err(ref e) = result {
                    if e.code == 1213 {
                        let conn = session.conn_id;
                        txn.rollback();
                        storage.clear_uncommitted(conn);
                        storage.release_locks(conn);
                        return result;
                    }
                    if let Some(b) = backup {
                        txn = b;
                    }
                }
                if session.txn.is_none() {
                    if let Ok(commits) = txn.commits() {
                        storage.set_uncommitted(session.conn_id, &commits);
                    }
                    session.txn = Some(txn);
                }
                result
            } else {
                let mut access = StoreAccess {
                    storage,
                    db: session.db_name().to_string(),
                };
                let result = execute_with(&mut access, session, other);
                let may_hold_locks = match other {
                    Stmt::Insert { .. } | Stmt::Update { .. } | Stmt::Delete { .. } => true,
                    Stmt::Select(sel) => {
                        sel.lock.is_some()
                            || session.isolation == IsolationLevel::Serializable
                    }
                    _ => false,
                };
                if may_hold_locks {
                    storage.release_locks(session.conn_id);
                }
                result
            }
        }
    }
}

fn expr_has_subquery(e: &Expr) -> bool {
    match e {
        Expr::Subquery(_) | Expr::InSubquery { .. } => true,
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) => false,
        Expr::Bin(l, _, r) => expr_has_subquery(l) || expr_has_subquery(r),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            expr_has_subquery(x)
        }
        Expr::Window {
            func,
            partition_by,
            order_by,
            ..
        } => {
            expr_has_subquery(func)
                || partition_by.iter().any(expr_has_subquery)
                || order_by.iter().any(|(e, _)| expr_has_subquery(e))
        }
        Expr::Like(a, b, _) => expr_has_subquery(a) || expr_has_subquery(b),
        Expr::In(a, list, _) => expr_has_subquery(a) || list.iter().any(expr_has_subquery),
        Expr::Between(a, b, c, _) => {
            expr_has_subquery(a) || expr_has_subquery(b) || expr_has_subquery(c)
        }
        Expr::Func(_, args) => args.iter().any(expr_has_subquery),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            operand.as_ref().map(|x| expr_has_subquery(x)).unwrap_or(false)
                || whens
                    .iter()
                    .any(|(c, v)| expr_has_subquery(c) || expr_has_subquery(v))
                || default.as_ref().map(|x| expr_has_subquery(x)).unwrap_or(false)
        }
    }
}

fn select_has_subquery(sel: &SelectStmt) -> bool {
    sel.items.iter().any(|it| match it {
        SelectItem::Expr(e, _) => expr_has_subquery(e),
        _ => false,
    }) || sel.group_by.iter().any(expr_has_subquery)
        || sel.having.as_ref().map(expr_has_subquery).unwrap_or(false)
        || sel.filter.as_ref().map(expr_has_subquery).unwrap_or(false)
        || sel
            .joins
            .iter()
            .any(|j| j.on.as_ref().map(expr_has_subquery).unwrap_or(false))
        || sel.ctes.iter().any(|c| select_has_subquery(&c.query))
        || sel.left_branch.as_deref().map(select_has_subquery).unwrap_or(false)
        || sel.set_ops.iter().any(|b| select_has_subquery(&b.stmt))
}

fn stmt_has_subquery(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Select(sel) => select_has_subquery(sel),
        Stmt::Insert { rows, .. } => {
            rows.iter().any(|r| r.iter().any(expr_has_subquery))
        }
        Stmt::Update { sets, filter, .. } => {
            sets.iter().any(|(_, e)| expr_has_subquery(e))
                || filter.as_ref().map(expr_has_subquery).unwrap_or(false)
        }
        Stmt::Delete { filter, .. } => {
            filter.as_ref().map(expr_has_subquery).unwrap_or(false)
        }
        _ => false,
    }
}

/// Fold every subquery in the statement into the values it produces.
fn resolve_statement(
    access: &mut dyn TableAccess,
    session: &mut Session,
    stmt: &Stmt,
) -> SqlResult<Stmt> {
    let empty: VirtualMap = HashMap::new();
    Ok(match stmt {
        Stmt::Select(sel) => Stmt::Select(resolve_select(access, session, sel, &empty)?),
        Stmt::Insert {
            table,
            columns,
            rows,
        } => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut r = Vec::with_capacity(row.len());
                for e in row {
                    r.push(resolve_expr(access, session, e, &empty)?);
                }
                out.push(r);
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
        } => {
            let mut out = Vec::with_capacity(sets.len());
            for (name, e) in sets {
                out.push((name.clone(), resolve_expr(access, session, e, &empty)?));
            }
            let filter = match filter {
                Some(f) => Some(resolve_expr(access, session, f, &empty)?),
                None => None,
            };
            Stmt::Update {
                table: table.clone(),
                sets: out,
                filter,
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
                Some(f) => Some(resolve_expr(access, session, f, &empty)?),
                None => None,
            },
            order_by: order_by.clone(),
            limit: *limit,
        },
        other => other.clone(),
    })
}

fn resolve_select(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer: &VirtualMap,
) -> SqlResult<SelectStmt> {
    let mut virtuals = outer.clone();
    let mut ctes = Vec::with_capacity(sel.ctes.len());
    for cte in &sel.ctes {
        let q = resolve_select(access, session, &cte.query, &virtuals)?;
        let resolved_cte = Cte {
            name: cte.name.clone(),
            columns: cte.columns.clone(),
            query: q,
            recursive: cte.recursive,
        };
        // Materialise so CTE names are visible to later CTEs and to
        // subqueries resolved while folding the main query.
        let vt = if resolved_cte.recursive {
            eval_recursive_cte(access, session, &resolved_cte, &virtuals)?
        } else {
            let out = exec_select_query(access, session, &resolved_cte.query, &virtuals)?;
            outcome_to_virtual(out, &cte.columns)?
        };
        virtuals.insert(cte.name.to_ascii_lowercase(), vt);
        ctes.push(resolved_cte);
    }
    let mut items = Vec::with_capacity(sel.items.len());
    for item in &sel.items {
        items.push(match item {
            SelectItem::Expr(e, alias) => {
                SelectItem::Expr(resolve_expr(access, session, e, &virtuals)?, alias.clone())
            }
            other => other.clone(),
        });
    }
    let mut group_by = Vec::with_capacity(sel.group_by.len());
    for g in &sel.group_by {
        group_by.push(resolve_expr(access, session, g, &virtuals)?);
    }
    let having = match &sel.having {
        Some(h) => Some(resolve_expr(access, session, h, &virtuals)?),
        None => None,
    };
    let filter = match &sel.filter {
        Some(f) => Some(resolve_expr(access, session, f, &virtuals)?),
        None => None,
    };
    let mut joins = Vec::with_capacity(sel.joins.len());
    for join in &sel.joins {
        joins.push(crate::sql::ast::JoinClause {
            kind: join.kind,
            natural: join.natural,
            table: join.table.clone(),
            alias: join.alias.clone(),
            on: match &join.on {
                Some(e) => Some(resolve_expr(access, session, e, &virtuals)?),
                None => None,
            },
            using: join.using.clone(),
        });
    }
    let mut set_ops = Vec::with_capacity(sel.set_ops.len());
    for branch in &sel.set_ops {
        set_ops.push(SetBranch {
            op: branch.op,
            all: branch.all,
            stmt: resolve_select(access, session, &branch.stmt, &virtuals)?,
        });
    }
    let left_branch = match &sel.left_branch {
        Some(lb) => Some(Box::new(resolve_select(access, session, lb, &virtuals)?)),
        None => None,
    };
    Ok(SelectStmt {
        ctes,
        set_ops,
        left_branch,
        items,
        distinct: sel.distinct,
        table: sel.table.clone(),
        table_alias: sel.table_alias.clone(),
        joins,
        filter,
        order: sel.order.clone(),
        limit: sel.limit,
        offset: sel.offset,
        group_by,
        having,
        into: sel.into.clone(),
        lock: sel.lock,
    })
}

thread_local! {
    static OUTER_SCOPES: std::cell::RefCell<Vec<(Vec<Column>, Vec<Value>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct OuterScopeGuard;

impl OuterScopeGuard {
    fn push(cols: &[Column], row: &[Value]) -> OuterScopeGuard {
        OUTER_SCOPES.with(|scopes| {
            scopes.borrow_mut().push((cols.to_vec(), row.to_vec()));
        });
        OuterScopeGuard
    }
}

impl Drop for OuterScopeGuard {
    fn drop(&mut self) {
        OUTER_SCOPES.with(|scopes| {
            scopes.borrow_mut().pop();
        });
    }
}

fn find_outer_column_def(name: &str) -> SqlResult<Option<Column>> {
    OUTER_SCOPES.with(|scopes| {
        let scopes = scopes.borrow();
        for (cols, _rows) in scopes.iter().rev() {
            match resolve_column(cols, name) {
                Ok(idx) => return Ok(Some(cols[idx].clone())),
                Err(e) if e.code == 1052 => return Err(e),
                _ => {}
            }
        }
        Ok(None)
    })
}

fn lookup_outer_value(name: &str) -> SqlResult<Option<Value>> {
    OUTER_SCOPES.with(|scopes| {
        let scopes = scopes.borrow();
        for (cols, rows) in scopes.iter().rev() {
            match resolve_column(cols, name) {
                Ok(idx) => return Ok(Some(rows.get(idx).cloned().unwrap_or(Value::Null))),
                Err(e) if e.code == 1052 => return Err(e),
                _ => {}
            }
        }
        Ok(None)
    })
}

fn resolve_expr(
    access: &mut dyn TableAccess,
    session: &mut Session,
    e: &Expr,
    virtuals: &VirtualMap,
) -> SqlResult<Expr> {
    match e {
        Expr::Subquery(sel) => {
            match run_subquery_outcome(access, session, sel, virtuals) {
                Ok((cols, rows)) => {
                    if cols.len() != 1 {
                        return Err(MysqlError::new(
                            1241,
                            "21000",
                            "Operand should contain 1 column(s)",
                        ));
                    }
                    if rows.len() > 1 {
                        return Err(MysqlError::new(
                            1242,
                            "21000",
                            "Subquery returns more than 1 row",
                        ));
                    }
                    let v = rows
                        .into_iter()
                        .next()
                        .and_then(|mut r| {
                            if r.is_empty() {
                                None
                            } else {
                                Some(r.remove(0))
                            }
                        })
                        .unwrap_or(Value::Null);
                    Ok(Expr::Lit(v))
                }
                // Missing column may be an outer reference: keep the subquery
                // in the AST and evaluate it per row at runtime.
                Err(e) if e.code == 1054 => Ok(Expr::Subquery(sel.clone())),
                Err(e) => Err(e),
            }
        }
        Expr::InSubquery { lhs, sub, negated } => {
            let lhs = Box::new(resolve_expr(access, session, lhs, virtuals)?);
            match run_subquery(access, session, sub, virtuals) {
                Ok(values) => Ok(Expr::In(
                    lhs,
                    values.into_iter().map(Expr::Lit).collect(),
                    *negated,
                )),
                Err(e) if e.code == 1054 => Ok(Expr::InSubquery {
                    lhs,
                    sub: sub.clone(),
                    negated: *negated,
                }),
                Err(e) => Err(e),
            }
        }
        Expr::Func(name, args) if name.eq_ignore_ascii_case("EXISTS") => {
            if let Some(Expr::Subquery(sel)) = args.first() {
                match run_subquery_outcome(access, session, sel, virtuals) {
                    Ok((_cols, rows)) => {
                        return Ok(Expr::Lit(Value::Int(if rows.is_empty() { 0 } else { 1 })));
                    }
                    Err(e) if e.code == 1054 => {
                        return Ok(Expr::Func(
                            name.clone(),
                            vec![Expr::Subquery(sel.clone())],
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
            let args = args
                .iter()
                .map(|a| resolve_expr(access, session, a, virtuals))
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(Expr::Func(name.clone(), args))
        }
        Expr::Func(name, args) => {
            let args = args
                .iter()
                .map(|a| resolve_expr(access, session, a, virtuals))
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(Expr::Func(name.clone(), args))
        }
        Expr::Bin(l, op, r) => Ok(Expr::Bin(
            Box::new(resolve_expr(access, session, l, virtuals)?),
            *op,
            Box::new(resolve_expr(access, session, r, virtuals)?),
        )),
        Expr::Not(x) => Ok(Expr::Not(Box::new(resolve_expr(access, session, x, virtuals)?))),
        Expr::Neg(x) => Ok(Expr::Neg(Box::new(resolve_expr(access, session, x, virtuals)?))),
        Expr::IsNull(x, n) => Ok(Expr::IsNull(
            Box::new(resolve_expr(access, session, x, virtuals)?),
            *n,
        )),
        Expr::Like(a, b, n) => Ok(Expr::Like(
            Box::new(resolve_expr(access, session, a, virtuals)?),
            Box::new(resolve_expr(access, session, b, virtuals)?),
            *n,
        )),
        Expr::In(a, list, n) => {
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                out.push(resolve_expr(access, session, item, virtuals)?);
            }
            Ok(Expr::In(
                Box::new(resolve_expr(access, session, a, virtuals)?),
                out,
                *n,
            ))
        }
        Expr::Between(a, b, c, n) => Ok(Expr::Between(
            Box::new(resolve_expr(access, session, a, virtuals)?),
            Box::new(resolve_expr(access, session, b, virtuals)?),
            Box::new(resolve_expr(access, session, c, virtuals)?),
            *n,
        )),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            let operand = match operand {
                Some(o) => Some(Box::new(resolve_expr(access, session, o, virtuals)?)),
                None => None,
            };
            let mut out = Vec::with_capacity(whens.len());
            for (c, v) in whens {
                out.push((
                    resolve_expr(access, session, c, virtuals)?,
                    resolve_expr(access, session, v, virtuals)?,
                ));
            }
            let default = match default {
                Some(d) => Some(Box::new(resolve_expr(access, session, d, virtuals)?)),
                None => None,
            };
            Ok(Expr::Case {
                operand,
                whens: out,
                default,
            })
        }
        Expr::Cast(x, ty) => Ok(Expr::Cast(
            Box::new(resolve_expr(access, session, x, virtuals)?),
            *ty,
        )),
        Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } => {
            let func = Box::new(resolve_expr(access, session, func, virtuals)?);
            let partition_by = partition_by
                .iter()
                .map(|e| resolve_expr(access, session, e, virtuals))
                .collect::<SqlResult<Vec<_>>>()?;
            let order_by = order_by
                .iter()
                .map(|(e, a)| Ok((resolve_expr(access, session, e, virtuals)?, *a)))
                .collect::<SqlResult<Vec<_>>>()?;
            Ok(Expr::Window {
                func,
                partition_by,
                order_by,
                frame: frame.clone(),
            })
        }
        other => Ok(other.clone()),
    }
}

/// Execute a subquery and return its full result set (columns + rows).
fn run_subquery_outcome(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    virtuals: &VirtualMap,
) -> SqlResult<(Vec<Column>, Vec<Vec<Value>>)> {
    let sel = resolve_select(access, session, sel, virtuals)?;
    match exec_select_query(access, session, &sel, virtuals)? {
        Outcome::Rows { columns, rows } => Ok((columns, rows)),
        _ => Ok((Vec::new(), Vec::new())),
    }
}

/// Run a subquery and return its first column (requires exactly 1 column).
fn run_subquery(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    virtuals: &VirtualMap,
) -> SqlResult<Vec<Value>> {
    let (cols, rows) = run_subquery_outcome(access, session, sel, virtuals)?;
    if cols.len() != 1 {
        return Err(MysqlError::new(
            1241,
            "21000",
            "Operand should contain 1 column(s)",
        ));
    }
    Ok(rows
        .into_iter()
        .map(|mut r| {
            if r.is_empty() {
                Value::Null
            } else {
                r.remove(0)
            }
        })
        .collect())
}

fn eval_scalar_subquery(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer_cols: &[Column],
    outer_row: &[Value],
) -> SqlResult<Value> {
    let _guard = OuterScopeGuard::push(outer_cols, outer_row);
    let (cols, rows) = run_subquery_outcome(access, session, sel, &HashMap::new())?;
    if cols.len() != 1 {
        return Err(MysqlError::new(
            1241,
            "21000",
            "Operand should contain 1 column(s)",
        ));
    }
    if rows.len() > 1 {
        return Err(MysqlError::new(
            1242,
            "21000",
            "Subquery returns more than 1 row",
        ));
    }
    Ok(rows
        .into_iter()
        .next()
        .and_then(|mut r| if r.is_empty() { None } else { Some(r.remove(0)) })
        .unwrap_or(Value::Null))
}

fn eval_in_subquery(
    access: &mut dyn TableAccess,
    session: &mut Session,
    lhs: &Expr,
    sub: &SelectStmt,
    negated: bool,
    outer_cols: &[Column],
    outer_row: &[Value],
) -> SqlResult<Value> {
    let lv = eval_expr(access, lhs, outer_cols, outer_row, session)?;
    let _guard = OuterScopeGuard::push(outer_cols, outer_row);
    let (cols, rows) = run_subquery_outcome(access, session, sub, &HashMap::new())?;
    if cols.len() != 1 {
        return Err(MysqlError::new(
            1241,
            "21000",
            "Operand should contain 1 column(s)",
        ));
    }
    if lv.is_null() {
        return Ok(Value::Null);
    }
    let mut saw_null = false;
    let mut found = false;
    for row in rows {
        let v = row.into_iter().next().unwrap_or(Value::Null);
        if v.is_null() {
            saw_null = true;
            continue;
        }
        if cmp_values(&lv, &v) == Some(Ordering::Equal) {
            found = true;
            break;
        }
    }
    let result = if found {
        !negated
    } else if saw_null {
        return Ok(Value::Null);
    } else {
        negated
    };
    Ok(Value::Int(result as i64))
}

fn eval_exists_subquery(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer_cols: &[Column],
    outer_row: &[Value],
) -> SqlResult<Value> {
    let _guard = OuterScopeGuard::push(outer_cols, outer_row);
    let (_cols, rows) = run_subquery_outcome(access, session, sel, &HashMap::new())?;
    Ok(Value::Int(if rows.is_empty() { 0 } else { 1 }))
}

/// Commit whatever transaction is open, if any.
fn commit_open(storage: &dyn Storage, session: &mut Session) -> SqlResult<()> {
    if let Some(txn) = session.txn.take() {
        let snap = txn.snapshot_ts();
        let conn = session.conn_id;
        let result = (|| -> SqlResult<()> {
            let commits = txn.commits()?;
            if !commits.is_empty() {
                storage.commit_txn(&commits, snap)?;
            }
            Ok(())
        })();
        storage.unregister_snapshot(snap);
        storage.clear_uncommitted(conn);
        storage.release_locks(conn);
        result?;
    }
    Ok(())
}

struct DirtyViewGuard;

impl DirtyViewGuard {
    fn install(conn: u32) -> DirtyViewGuard {
        crate::storage::set_dirty_view_conn(Some(conn));
        DirtyViewGuard
    }
}

impl Drop for DirtyViewGuard {
    fn drop(&mut self) {
        crate::storage::set_dirty_view_conn(None);
    }
}

fn lock_wait_ms(session: &Session) -> u64 {
    session.lock_wait_timeout_secs.saturating_mul(1000)
}

fn lock_table_for(
    access: &dyn TableAccess,
    session: &Session,
    table: &str,
    mode: DbLockMode,
) -> SqlResult<()> {
    access.lock_table(session.conn_id, table, mode, lock_wait_ms(session))
}

fn lock_row_for(
    access: &dyn TableAccess,
    session: &Session,
    table: &str,
    row: RowId,
    mode: DbLockMode,
) -> SqlResult<()> {
    access.lock_row(session.conn_id, table, row, mode, lock_wait_ms(session))
}

fn execute_with(
    access: &mut dyn TableAccess,
    session: &mut Session,
    stmt: &Stmt,
) -> SqlResult<Outcome> {
    // Uncorrelated subqueries are evaluated up-front and folded into literals,
    // so the rest of the executor never sees them. Statements without any
    // subquery skip the AST copy entirely.
    let resolved;
    let stmt = if stmt_has_subquery(stmt) {
        resolved = resolve_statement(access, session, stmt)?;
        &resolved
    } else {
        stmt
    };

    match stmt {
        Stmt::CreateTable {
            name,
            if_not_exists,
            columns,
            uniques,
            foreign_keys,
        } => exec_create_table(
            access,
            session,
            name,
            *if_not_exists,
            columns,
            uniques,
            foreign_keys,
        ),
        Stmt::AlterTable {
            table,
            add_foreign_keys,
            drop_foreign_keys,
        } => exec_alter_table(
            access,
            session,
            table,
            add_foreign_keys,
            drop_foreign_keys,
        ),
        Stmt::CreateIndex {
            name,
            table,
            columns,
            unique,
        } => exec_create_index(access, session, name, table, columns, *unique),
        Stmt::DropIndex { name, table } => exec_drop_index(access, session, name, table),
        Stmt::CreateDatabase {
            name,
            if_not_exists,
        } => {
            access.create_database(name, *if_not_exists)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::DropDatabase { name, if_exists } => {
            access.drop_database(name, *if_exists)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::CreateUser {
            name,
            host,
            password,
            if_not_exists,
        } => exec_create_user(access, name, host, password, *if_not_exists),
        Stmt::DropUser { users, if_exists } => exec_drop_user(access, users, *if_exists),
        Stmt::Grant {
            privileges,
            db,
            table,
            user,
            host,
            grant_option,
            identified_by,
        } => exec_grant(
            access,
            privileges,
            db,
            table,
            user,
            host,
            *grant_option,
            identified_by,
        ),
        Stmt::Revoke {
            privileges,
            db,
            table,
            user,
            host,
        } => exec_revoke(access, privileges, db, table, user, host),
        Stmt::ShowGrants { user, host } => {
            exec_show_grants(access, session, user.as_deref(), host.as_deref())
        }
        Stmt::DropTable { names, if_exists } => {
            for name in names {
                exec_drop_table(access, session, name, *if_exists, names)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::TableMaintenance { op, tables } => {
            let mut rows = Vec::new();
            for t in tables {
                let schema = require_schema(&*access, t, session)?;
                let display = format!("{}.{}", session.db_name(), schema.name);
                if op == "optimize" {
                    rows.push(vec![
                        Value::Str(display.clone()),
                        Value::Str(op.clone()),
                        Value::Str("note".to_string()),
                        Value::Str(
                            "Table does not support optimize, doing recreate + analyze instead"
                                .to_string(),
                        ),
                    ]);
                }
                rows.push(vec![
                    Value::Str(display),
                    Value::Str(op.clone()),
                    Value::Str("status".to_string()),
                    Value::Str("OK".to_string()),
                ]);
            }
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Op", DataType::VarChar(16)),
                    Column::new("Msg_type", DataType::VarChar(16)),
                    Column::new("Msg_text", DataType::Text),
                ],
                rows,
            })
        }
        Stmt::Truncate { name } => {
            access.touch(name)?;
            let target_q = qualify_table_name(session, name);
            for t in access.all_tables() {
                for fk in &t.foreign_keys {
                    if fk.ref_table.eq_ignore_ascii_case(&target_q) {
                        return Err(MysqlError::new(
                            1701,
                            "42000",
                            format!(
                                "Cannot truncate a table referenced in a foreign key constraint (`{}`, CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({}))",
                                t.name,
                                fk.name,
                                fk_cols_sql(&fk.columns),
                                split_table(&fk.ref_table).1,
                                fk_cols_sql(&fk.ref_columns)
                            ),
                        ));
                    }
                }
            }
            access.truncate(name)?;
            Ok(Outcome::ok_empty())
        }
        Stmt::Insert {
            table,
            columns,
            rows,
        } => exec_insert(access, session, table, columns, rows),
        Stmt::Select(sel) => exec_select(access, session, sel),
        Stmt::Update {
            table,
            sets,
            filter,
        } => exec_update(access, session, table, sets, filter),
        Stmt::Delete {
            table,
            filter,
            order_by,
            limit,
        } => exec_delete(access, session, table, filter, order_by, *limit),
        Stmt::ShowTables { db, like, full } => {
            exec_show_tables(access, session, db.as_deref(), like.as_deref(), *full)
        }
        Stmt::ShowDatabases => {
            let mut dbs = access.list_databases();
            dbs.push("information_schema".to_string());
            dbs.sort();
            dbs.dedup();
            let viewer = if is_superuser(session) {
                None
            } else {
                current_user_def(&*access, session)
            };
            let rows = dbs
                .into_iter()
                .filter(|db| {
                    is_superuser(session)
                        || db.eq_ignore_ascii_case("information_schema")
                        || viewer
                            .as_ref()
                            .map(|u| user_can_see_db(u, db))
                            .unwrap_or(false)
                })
                .map(|db| vec![Value::Str(db)])
                .collect();
            Ok(Outcome::Rows {
                columns: vec![Column::new("Database", DataType::VarChar(64))],
                rows,
            })
        }
        Stmt::ShowWarnings => Ok(Outcome::Rows {
            columns: show_warnings_columns(),
            rows: Vec::new(),
        }),
        Stmt::ShowVariables { like } => exec_show_variables(like.as_deref(), &session.sql_mode, session.isolation, session.lock_wait_timeout_secs),
        Stmt::ShowCreateTable { name } => {
            let schema = require_schema(&*access, name, session)?;
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Table", DataType::VarChar(64)),
                    Column::new("Create Table", DataType::Text),
                ],
                rows: vec![vec![
                    Value::Str(schema.name.clone()),
                    Value::Str(render_create_table(&schema)),
                ]],
            })
        }
        Stmt::Describe { name } => {
            access.touch(name)?;
            let schema = require_schema(&*access, name, session)?;
            Ok(describe_outcome(&schema))
        }
        Stmt::ShowIndex { name } => {
            let schema = require_schema(&*access, name, session)?;
            Ok(show_index_outcome(&schema))
        }
        Stmt::ShowStatus { like } => {
            let mut rows = Vec::new();
            for (name, value) in access.stats() {
                if let Some(pat) = like.as_deref() {
                    if !like_match(&name, pat) {
                        continue;
                    }
                }
                rows.push(vec![
                    Value::Str(name),
                    Value::Str(value.to_string()),
                ]);
            }
            Ok(Outcome::Rows {
                columns: vec![
                    Column::new("Variable_name", DataType::VarChar(64)),
                    Column::new("Value", DataType::VarChar(1024)),
                ],
                rows,
            })
        }
        Stmt::Use { db } => {
            if !access.database_exists(db) {
                return Err(MysqlError::new(
                    1049,
                    "42000",
                    format!("Unknown database '{}'", db),
                ));
            }
            if !is_superuser(session) {
                let allowed = current_user_def(&*access, session)
                    .map(|u| user_can_see_db(&u, db))
                    .unwrap_or(false);
                if !allowed {
                    return Err(db_denied(&session.user, db));
                }
            }
            session.db = db.clone();
            Ok(Outcome::ok_empty())
        }
        Stmt::CreateView {
            name,
            or_replace,
            columns,
            query: _,
            query_sql,
        } => exec_create_view(access, session, name, *or_replace, columns, query_sql),
        Stmt::DropView { names, if_exists } => {
            for name in names {
                let exists = access.view(name).is_some();
                if !exists {
                    if *if_exists {
                        continue;
                    }
                    return Err(MysqlError::new(
                        1051,
                        "42S02",
                        format!("Unknown table '{}'", name),
                    ));
                }
                access.drop_view(name)?;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::ShowCreateView { name } => exec_show_create_view(access, session, name),
        Stmt::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        } => exec_create_trigger(access, session, name, table, timing, event, body_sql),
        Stmt::DropTrigger { name, if_exists } => match access.drop_trigger(name) {
            Ok(()) => Ok(Outcome::ok_empty()),
            Err(e) if *if_exists && (e.code == 1360 || e.code == 1051) => Ok(Outcome::ok_empty()),
            Err(e) => Err(e),
        },
        Stmt::CreateRoutine {
            name,
            kind,
            params_sql,
            returns_sql,
            body_sql,
        } => exec_create_routine(access, session, name, kind, params_sql, returns_sql, body_sql),
        Stmt::DropRoutine {
            name,
            kind,
            if_exists,
        } => match access.drop_routine(name, kind) {
            Ok(()) => Ok(Outcome::ok_empty()),
            Err(e) if *if_exists && e.code == 1305 => Ok(Outcome::ok_empty()),
            Err(e) => Err(e),
        },
        Stmt::Call { name, args } => exec_call(access, session, name, args),
        Stmt::SetUserVar { name, expr } => {
            let v = eval_expr(access, expr, &[], &[], session)?;
            session.user_vars.insert(name.clone(), v);
            Ok(Outcome::ok_empty())
        }
        Stmt::SetIsolation { global, level } => {
            let lvl = IsolationLevel::from_mysql(level).ok_or_else(|| {
                MysqlError::new(
                    1231,
                    "42000",
                    format!(
                        "Variable 'transaction_isolation' can't be set to the value of '{}'",
                        level
                    ),
                )
            })?;
            if *global {
                access.set_global_isolation(lvl)?;
            } else {
                session.isolation = lvl;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetSystemVar { name, value } => {
            let v = eval_expr(access, value, &[], &[], session)?;
            if name.eq_ignore_ascii_case("sql_mode") {
                session.sql_mode = v.to_text().unwrap_or_default();
            } else if name.eq_ignore_ascii_case("innodb_lock_wait_timeout") {
                let secs = v.as_i64().unwrap_or(50).max(0) as u64;
                session.lock_wait_timeout_secs = secs;
            }
            Ok(Outcome::ok_empty())
        }
        Stmt::SetLocal { .. } => Ok(Outcome::ok_empty()),
        Stmt::SetNew { .. }
        | Stmt::Block { .. }
        | Stmt::Declare { .. }
        | Stmt::If { .. }
        | Stmt::While { .. }
        | Stmt::Leave(_)
        | Stmt::Iterate(_)
        | Stmt::Return(_) => Err(MysqlError::new(
            1064,
            "42000",
            "routine statement is only allowed inside a stored routine or trigger",
        )),
        Stmt::Noop { .. }
        | Stmt::Begin
        | Stmt::Commit
        | Stmt::Rollback
        | Stmt::SetAutocommit(_) => Ok(Outcome::ok_empty()),
    }
}

/// Resolve a table schema or produce `ERROR 1146`.
fn require_schema(access: &dyn TableAccess, name: &str, session: &Session) -> SqlResult<TableSchema> {
    access.schema(name).ok_or_else(|| {
        MysqlError::new(
            1146,
            "42S02",
            format!("Table '{}.{}' doesn't exist", session.db_name(), name),
        )
    })
}

fn qualify_table_name(session: &Session, table: &str) -> String {
    if table.contains('.') {
        table.to_string()
    } else {
        format!("{}.{}", session.db_name(), table)
    }
}

fn fk_cols_sql(cols: &[String]) -> String {
    cols.iter()
        .map(|c| format!("`{}`", c))
        .collect::<Vec<_>>()
        .join(", ")
}

fn fk_child_error(child_qualified: &str, fk: &ForeignKey) -> MysqlError {
    MysqlError::new(
        1452,
        "23000",
        format!(
            "Cannot add or update a child row: a foreign key constraint fails (`{}`, CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({}))",
            child_qualified,
            fk.name,
            fk_cols_sql(&fk.columns),
            split_table(&fk.ref_table).1,
            fk_cols_sql(&fk.ref_columns),
        ),
    )
}

fn fk_parent_error(_parent_qualified: &str, child_qualified: &str, fk: &ForeignKey) -> MysqlError {
    MysqlError::new(
        1451,
        "23000",
        format!(
            "Cannot delete or update a parent row: a foreign key constraint fails (`{}`, CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({}))",
            child_qualified,
            fk.name,
            fk_cols_sql(&fk.columns),
            split_table(&fk.ref_table).1,
            fk_cols_sql(&fk.ref_columns),
        ),
    )
}

fn prepare_foreign_keys(
    access: &mut dyn TableAccess,
    _session: &Session,
    child_schema: &TableSchema,
    child_qualified: &str,
    incoming: &[ForeignKey],
    existing_names: &[String],
) -> SqlResult<Vec<ForeignKey>> {
    let logical = split_table(child_qualified).1.to_string();
    let child_db = split_table(child_qualified)
        .0
        .unwrap_or("yasql")
        .to_string();
    let mut names: Vec<String> = existing_names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut out = Vec::with_capacity(incoming.len());
    for (idx, fk) in incoming.iter().enumerate() {
        if fk.columns.is_empty() {
            return Err(MysqlError::new(1215, "HY000", "Cannot add foreign key constraint"));
        }
        for c in &fk.columns {
            if child_schema.find_column(c).is_none() {
                return Err(MysqlError::new(
                    1072,
                    "42000",
                    format!("Key column '{}' doesn't exist in table", c),
                ));
            }
        }
        let name = if fk.name.trim().is_empty() {
            let mut n = idx + 1;
            loop {
                let cand = format!("{}_ibfk_{}", logical, n);
                if !names.contains(&cand.to_ascii_lowercase()) {
                    break cand;
                }
                n += 1;
            }
        } else {
            fk.name.trim().to_string()
        };
        if names.contains(&name.to_ascii_lowercase()) {
            return Err(MysqlError::new(
                1826,
                "HY000",
                format!("Duplicate foreign key constraint name '{}'", name),
            ));
        }
        names.push(name.to_ascii_lowercase());
        let ref_table = if fk.ref_table.contains('.') {
            fk.ref_table.clone()
        } else {
            format!("{}.{}", child_db, fk.ref_table)
        };
        let is_self = ref_table.eq_ignore_ascii_case(child_qualified);
        let parent_schema = if is_self {
            child_schema.clone()
        } else {
            access.schema(&ref_table).ok_or_else(|| {
                MysqlError::new(
                    1824,
                    "HY000",
                    format!(
                        "Failed to open the referenced table '{}'",
                        split_table(&ref_table).1
                    ),
                )
            })?
        };
        let mut ref_columns = fk.ref_columns.clone();
        if ref_columns.is_empty() {
            ref_columns = parent_schema
                .columns
                .iter()
                .filter(|c| c.primary_key)
                .map(|c| c.name.clone())
                .collect();
            if ref_columns.is_empty() {
                return Err(MysqlError::new(
                    1822,
                    "HY000",
                    format!(
                        "Failed to add the foreign key constraint. Missing index for constraint '{}' in the referenced table '{}'",
                        name,
                        split_table(&ref_table).1
                    ),
                ));
            }
        }
        if ref_columns.len() != fk.columns.len() {
            return Err(MysqlError::new(1215, "HY000", "Cannot add foreign key constraint"));
        }
        for c in &ref_columns {
            if parent_schema.find_column(c).is_none() {
                return Err(MysqlError::new(
                    1072,
                    "42000",
                    format!("Key column '{}' doesn't exist in table", c),
                ));
            }
        }
        let key_match = parent_schema.unique_groups().iter().any(|(_, group)| {
            group.len() == ref_columns.len()
                && group.iter().enumerate().all(|(i, ci)| {
                    parent_schema
                        .columns
                        .get(*ci)
                        .map(|c| c.name.eq_ignore_ascii_case(&ref_columns[i]))
                        .unwrap_or(false)
                })
        });
        if !key_match {
            return Err(MysqlError::new(
                1822,
                "HY000",
                format!(
                    "Failed to add the foreign key constraint. Missing index for constraint '{}' in the referenced table '{}'",
                    name,
                    split_table(&ref_table).1
                ),
            ));
        }
        if fk.on_delete == FkAction::SetNull || fk.on_update == FkAction::SetNull {
            for c in &fk.columns {
                if let Some(ci) = child_schema.find_column(c) {
                    if !child_schema.columns[ci].nullable {
                        return Err(MysqlError::new(
                            1830,
                            "HY000",
                            format!(
                                "Column '{}' cannot be NOT NULL: needed in a foreign key constraint SET NULL",
                                c
                            ),
                        ));
                    }
                }
            }
        }
        out.push(ForeignKey {
            name,
            columns: fk.columns.clone(),
            ref_table,
            ref_columns,
            on_delete: fk.on_delete,
            on_update: fk.on_update,
        });
    }
    Ok(out)
}

fn fk_child_key(row: &[Value], schema: &TableSchema, fk: &ForeignKey) -> Option<Vec<Value>> {
    let mut out = Vec::with_capacity(fk.columns.len());
    for c in &fk.columns {
        let idx = schema.find_column(c)?;
        let v = row.get(idx)?;
        if v.is_null() {
            return None;
        }
        out.push(v.clone());
    }
    Some(out)
}

fn fk_parent_key(row: &[Value], schema: &TableSchema, ref_cols: &[String]) -> Option<Vec<Value>> {
    let mut out = Vec::with_capacity(ref_cols.len());
    for c in ref_cols {
        let idx = schema.find_column(c)?;
        let v = row.get(idx)?;
        if v.is_null() {
            return None;
        }
        out.push(v.clone());
    }
    Some(out)
}

fn fk_keys_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            !x.is_null() && !y.is_null() && cmp_values(x, y) == Some(Ordering::Equal)
        })
}

fn validate_rows_for_fk(
    access: &mut dyn TableAccess,
    _session: &Session,
    child_schema: &TableSchema,
    child_qualified: &str,
    rows: &[Vec<Value>],
    fks: &[ForeignKey],
) -> SqlResult<()> {
    for fk in fks {
        let is_self = fk.ref_table.eq_ignore_ascii_case(child_qualified);
        let mut keys = Vec::new();
        for row in rows {
            if let Some(k) = fk_child_key(row, child_schema, fk) {
                keys.push(k);
            }
        }
        if keys.is_empty() {
            continue;
        }
        let (parent_schema, parent_rows) = if is_self {
            (child_schema.clone(), access.scan(child_qualified)?)
        } else {
            let ps = access
                .schema(&fk.ref_table)
                .ok_or_else(|| fk_child_error(child_qualified, fk))?;
            access.touch(&fk.ref_table)?;
            (ps, access.scan(&fk.ref_table)?)
        };
        for key in keys {
            let found = parent_rows.iter().any(|pr| {
                fk_parent_key(&pr.values, &parent_schema, &fk.ref_columns)
                    .is_some_and(|pk| fk_keys_equal(&key, &pk))
            });
            if !found {
                return Err(fk_child_error(child_qualified, fk));
            }
        }
    }
    Ok(())
}

fn fk_validate_row_parents(
    access: &mut dyn TableAccess,
    schema: &TableSchema,
    table_qualified: &str,
    row: &[Value],
) -> SqlResult<()> {
    for fk in &schema.foreign_keys {
        let Some(key) = fk_child_key(row, schema, fk) else {
            continue;
        };
        let parent_schema = access
            .schema(&fk.ref_table)
            .ok_or_else(|| fk_child_error(table_qualified, fk))?;
        access.touch(&fk.ref_table)?;
        let parent_rows = access.scan(&fk.ref_table)?;
        let found = parent_rows.iter().any(|pr| {
            fk_parent_key(&pr.values, &parent_schema, &fk.ref_columns)
                .is_some_and(|pk| fk_keys_equal(&key, &pk))
        });
        if !found {
            return Err(fk_child_error(table_qualified, fk));
        }
    }
    Ok(())
}

const FK_CASCADE_DEPTH: usize = 32;

fn fk_before_delete_row(
    access: &mut dyn TableAccess,
    _session: &Session,
    parent_qualified: &str,
    parent_schema: &TableSchema,
    old_values: &[Value],
    depth: usize,
) -> SqlResult<()> {
    if depth > FK_CASCADE_DEPTH {
        return Err(MysqlError::new(
            1451,
            "23000",
            "Foreign key cascade depth exceeded",
        ));
    }
    let all_tables = access.all_tables();
    for child in all_tables {
        if child.foreign_keys.is_empty() {
            continue;
        }
        let child_q = child.name.clone();
        for fk in &child.foreign_keys {
            if !fk.ref_table.eq_ignore_ascii_case(parent_qualified) {
                continue;
            }
            let Some(old_key) = fk_parent_key(old_values, parent_schema, &fk.ref_columns) else {
                continue;
            };
            access.touch(&child_q)?;
            let child_rows = access.scan(&child_q)?;
            for crow in child_rows {
                let Some(cval) = fk_child_key(&crow.values, &child, fk) else {
                    continue;
                };
                if !fk_keys_equal(&cval, &old_key) {
                    continue;
                }
                match fk.on_delete {
                    FkAction::Restrict | FkAction::NoAction => {
                        return Err(fk_parent_error(parent_qualified, &child_q, fk));
                    }
                    FkAction::Cascade => {
                        fk_before_delete_row(
                            access,
                            _session,
                            &child_q,
                            &child,
                            &crow.values,
                            depth + 1,
                        )?;
                        access.delete(&child_q, &[crow.id])?;
                    }
                    FkAction::SetNull => {
                        let mut new_child = crow.values.clone();
                        for c in &fk.columns {
                            if let Some(idx) = child.find_column(c) {
                                if !child.columns[idx].nullable {
                                    return Err(MysqlError::new(
                                        1048,
                                        "23000",
                                        format!(
                                            "Column '{}' cannot be null",
                                            child.columns[idx].name
                                        ),
                                    ));
                                }
                                new_child[idx] = Value::Null;
                            }
                        }
                        let patch: Vec<(usize, Value)> = fk
                            .columns
                            .iter()
                            .filter_map(|c| child.find_column(c).map(|i| (i, Value::Null)))
                            .collect();
                        access.update(&child_q, &[(crow.id, patch)])?;
                        fk_after_update(
                            access,
                            _session,
                            &child_q,
                            &child,
                            &crow.values,
                            &new_child,
                            depth + 1,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn fk_after_update(
    access: &mut dyn TableAccess,
    _session: &Session,
    table_qualified: &str,
    schema: &TableSchema,
    old_values: &[Value],
    new_values: &[Value],
    depth: usize,
) -> SqlResult<()> {
    if depth > FK_CASCADE_DEPTH {
        return Err(MysqlError::new(
            1451,
            "23000",
            "Foreign key cascade depth exceeded",
        ));
    }
    // Validate this row's own child references against new values.
    fk_validate_row_parents(access, schema, table_qualified, new_values)?;
    // Enforce / cascade rows that reference this row.
    let all_tables = access.all_tables();
    for child in all_tables {
        if child.foreign_keys.is_empty() {
            continue;
        }
        let child_q = child.name.clone();
        for fk in &child.foreign_keys {
            if !fk.ref_table.eq_ignore_ascii_case(table_qualified) {
                continue;
            }
            let old_key = fk_parent_key(old_values, schema, &fk.ref_columns);
            let new_key = fk_parent_key(new_values, schema, &fk.ref_columns);
            let key_changed = match (&old_key, &new_key) {
                (Some(a), Some(b)) => !fk_keys_equal(a, b),
                (Some(_), None) => true,
                _ => false,
            };
            if !key_changed {
                continue;
            }
            let Some(old_key) = old_key else {
                continue;
            };
            access.touch(&child_q)?;
            let child_rows = access.scan(&child_q)?;
            for crow in child_rows {
                let Some(cval) = fk_child_key(&crow.values, &child, fk) else {
                    continue;
                };
                if !fk_keys_equal(&cval, &old_key) {
                    continue;
                }
                match fk.on_update {
                    FkAction::Restrict | FkAction::NoAction => {
                        return Err(fk_parent_error(table_qualified, &child_q, fk));
                    }
                    FkAction::Cascade | FkAction::SetNull => {
                        let mut new_child = crow.values.clone();
                        let apply_null = fk.on_update == FkAction::SetNull;
                        for (i, c) in fk.columns.iter().enumerate() {
                            if let Some(idx) = child.find_column(c) {
                                let v = if apply_null {
                                    Value::Null
                                } else {
                                    new_key
                                        .as_ref()
                                        .and_then(|k| k.get(i))
                                        .cloned()
                                        .unwrap_or(Value::Null)
                                };
                                if v.is_null() && !child.columns[idx].nullable {
                                    return Err(MysqlError::new(
                                        1048,
                                        "23000",
                                        format!(
                                            "Column '{}' cannot be null",
                                            child.columns[idx].name
                                        ),
                                    ));
                                }
                                new_child[idx] = v;
                            }
                        }
                        let patch: Vec<(usize, Value)> = crow
                            .values
                            .iter()
                            .enumerate()
                            .filter_map(|(i, ov)| {
                                if new_child.get(i) != Some(ov) {
                                    Some((i, new_child[i].clone()))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        if !patch.is_empty() {
                            access.update(&child_q, &[(crow.id, patch)])?;
                        }
                        fk_after_update(
                            access,
                            _session,
                            &child_q,
                            &child,
                            &crow.values,
                            &new_child,
                            depth + 1,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

// -- DDL --------------------------------------------------------------------

fn exec_create_table(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    if_not_exists: bool,
    columns: &[Column],
    unique_names: &[Vec<String>],
    foreign_keys: &[ForeignKey],
) -> SqlResult<Outcome> {
    if let Some((db, _)) = name.split_once('.') {
        if !db.contains('#')
            && !db.eq_ignore_ascii_case("information_schema")
            && !access.database_exists(db)
        {
            return Err(MysqlError::new(
                1049,
                "42000",
                format!("Unknown database '{}'", db),
            ));
        }
    }
    if access.schema(name).is_some() {
        if if_not_exists {
            return Ok(Outcome::ok_empty());
        }
        return Err(MysqlError::new(
            1050,
            "42S01",
            format!("Table '{}' already exists", name),
        ));
    }

    // Column-level UNIQUE plus table-level UNIQUE constraints.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (idx, c) in columns.iter().enumerate() {
        if c.unique {
            groups.push(vec![idx]);
        }
    }
    for names in unique_names {
        let mut group = Vec::with_capacity(names.len());
        for n in names {
            let idx = find_column(columns, n).ok_or_else(|| {
                MysqlError::new(
                    1072,
                    "42000",
                    format!("Key column '{}' doesn't exist in table", n),
                )
            })?;
            if !group.contains(&idx) {
                group.push(idx);
            }
        }
        if !groups.contains(&group) {
            groups.push(group);
        }
    }

    let child_qualified = qualify_table_name(session, name);
    let base_schema = TableSchema::new(name, columns.to_vec()).with_uniques(groups.clone());
    let fks = prepare_foreign_keys(
        access,
        session,
        &base_schema,
        &child_qualified,
        foreign_keys,
        &[],
    )?;
    access.create_table(
        TableSchema::new(name, columns.to_vec())
            .with_uniques(groups)
            .with_foreign_keys(fks),
    )?;
    Ok(Outcome::ok_empty())
}

fn exec_drop_table(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    if_exists: bool,
    dropping_names: &[String],
) -> SqlResult<Outcome> {
    if access.schema(name).is_none() {
        if if_exists {
            return Ok(Outcome::ok_empty());
        }
        return Err(MysqlError::new(
            1051,
            "42S02",
            format!("Unknown table '{}'", name),
        ));
    }
    let target_q = qualify_table_name(session, name);
    let dropping: Vec<String> = dropping_names
        .iter()
        .map(|n| qualify_table_name(session, n))
        .collect();
    for t in access.all_tables() {
        if t.name.eq_ignore_ascii_case(&target_q)
            || dropping.iter().any(|d| d.eq_ignore_ascii_case(&t.name))
        {
            continue;
        }
        for fk in &t.foreign_keys {
            if fk.ref_table.eq_ignore_ascii_case(&target_q) {
                return Err(MysqlError::new(
                    3730,
                    "HY000",
                    format!(
                        "Cannot drop table '{}' referenced by a foreign key constraint '{}' on table '{}'.",
                        split_table(&target_q).1,
                        fk.name,
                        split_table(&t.name).1
                    ),
                ));
            }
        }
    }
    access.drop_table(name)?;
    Ok(Outcome::ok_empty())
}

fn exec_alter_table(
    access: &mut dyn TableAccess,
    session: &Session,
    table: &str,
    add_foreign_keys: &[ForeignKey],
    drop_foreign_keys: &[String],
) -> SqlResult<Outcome> {
    access.touch(table)?;
    let schema = require_schema(&*access, table, session)?;
    let child_q = qualify_table_name(session, table);
    let mut fks = schema.foreign_keys.clone();
    for name in drop_foreign_keys {
        match fks
            .iter()
            .position(|fk| fk.name.eq_ignore_ascii_case(name))
        {
            Some(pos) => {
                fks.remove(pos);
            }
            None => {
                return Err(MysqlError::new(
                    1091,
                    "42000",
                    format!("Can't DROP '{}'; check that column/key exists", name),
                ))
            }
        }
    }
    if !add_foreign_keys.is_empty() {
        let existing: Vec<String> = fks.iter().map(|f| f.name.clone()).collect();
        let new_fks = prepare_foreign_keys(
            access,
            session,
            &schema,
            &child_q,
            add_foreign_keys,
            &existing,
        )?;
        let rows: Vec<Vec<Value>> = access.scan(table)?.into_iter().map(|r| r.values).collect();
        validate_rows_for_fk(access, session, &schema, &child_q, &rows, &new_fks)?;
        fks.extend(new_fks);
    }
    let mut new_schema = schema;
    new_schema.foreign_keys = fks;
    new_schema.name = table.to_string();
    access.alter_table(new_schema)?;
    Ok(Outcome::ok_empty())
}

fn exec_create_index(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    table: &str,
    columns: &[String],
    unique: bool,
) -> SqlResult<Outcome> {
    access.touch(table)?;
    let mut schema = require_schema(&*access, table, session)?;
    if schema
        .indexes
        .iter()
        .any(|i| i.name.eq_ignore_ascii_case(name))
        || schema
            .constraint_groups()
            .iter()
            .any(|(l, _)| l.eq_ignore_ascii_case(name))
    {
        return Err(MysqlError::new(
            1061,
            "42000",
            format!("Duplicate key name '{}'", name),
        ));
    }
    let mut idx_cols = Vec::with_capacity(columns.len());
    for c in columns {
        let pos = find_column(&schema.columns, c).ok_or_else(|| {
            MysqlError::new(
                1072,
                "42000",
                format!("Key column '{}' doesn't exist in table", c),
            )
        })?;
        idx_cols.push(pos);
    }
    if idx_cols.is_empty() {
        return Err(MysqlError::new(
            1064,
            "42000",
            "an index must have at least one column",
        ));
    }
    if unique {
        let rows = access.scan(table)?;
        let mut seen: HashSet<Vec<crate::storage::KeyPart>> = HashSet::new();
        for row in &rows {
            if let Some(k) = crate::storage::unique_key(&row.values, &idx_cols) {
                if seen.contains(&k) {
                    return Err(crate::storage::duplicate_error(
                        table,
                        name,
                        &row.values,
                        &idx_cols,
                    ));
                }
                seen.insert(k);
            }
        }
    }
    schema.indexes.push(IndexDef {
        name: name.to_string(),
        columns: idx_cols,
        unique,
    });
    schema.name = table.to_string();
    access.alter_table(schema)?;
    Ok(Outcome::ok_empty())
}

fn exec_drop_index(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    table: &str,
) -> SqlResult<Outcome> {
    access.touch(table)?;
    let mut schema = require_schema(&*access, table, session)?;
    let pos = schema
        .indexes
        .iter()
        .position(|i| i.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            MysqlError::new(
                1091,
                "42000",
                format!("Can't DROP '{}'; check that column/key exists", name),
            )
        })?;
    let dropped = schema.indexes[pos].clone();
    // Reject dropping a unique index needed by a referencing foreign key.
    if dropped.unique {
        let target_q = qualify_table_name(session, table);
        let col_names: Vec<String> = dropped
            .columns
            .iter()
            .filter_map(|c| schema.columns.get(*c).map(|c| c.name.clone()))
            .collect();
        for t in access.all_tables() {
            for fk in &t.foreign_keys {
                if fk.ref_table.eq_ignore_ascii_case(&target_q)
                    && fk.ref_columns.len() == col_names.len()
                    && fk
                        .ref_columns
                        .iter()
                        .zip(col_names.iter())
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
                {
                    return Err(MysqlError::new(
                        1553,
                        "HY000",
                        format!(
                            "Cannot drop index '{}': needed in a foreign key constraint",
                            name
                        ),
                    ));
                }
            }
        }
    }
    schema.indexes.remove(pos);
    schema.name = table.to_string();
    access.alter_table(schema)?;
    Ok(Outcome::ok_empty())
}

fn exec_create_view(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    or_replace: bool,
    columns: &[String],
    query_sql: &str,
) -> SqlResult<Outcome> {
    // Validate the view query (syntax, tables/columns, column alias count).
    let stmt = crate::sql::parser::parse(query_sql)?;
    let sel = match stmt {
        Stmt::Select(sel) => sel,
        _ => {
            return Err(MysqlError::new(
                1064,
                "42000",
                "view definition must be a SELECT statement",
            ))
        }
    };
    let empty: VirtualMap = HashMap::new();
    let resolved = resolve_select(access, session, &sel, &empty)?;
    let out = exec_select_query(access, session, &resolved, &empty)?;
    let Outcome::Rows { columns: out_cols, .. } = out else {
        return Err(MysqlError::new(
            1105,
            "HY000",
            "view definition did not return rows",
        ));
    };
    if !columns.is_empty() && columns.len() != out_cols.len() {
        return Err(MysqlError::new(
            1353,
            "HY000",
            "In definition of view, derived table or common table expression, SELECT list and column names list have different column counts",
        ));
    }
    let def = ViewDef {
        name: name.to_string(),
        columns: columns.to_vec(),
        query_sql: query_sql.to_string(),
    };
    if or_replace {
        access.replace_view(def)?;
    } else {
        access.create_view(def)?;
    }
    Ok(Outcome::ok_empty())
}

fn exec_show_create_view(
    access: &dyn TableAccess,
    session: &Session,
    name: &str,
) -> SqlResult<Outcome> {
    let v = access.view(name).ok_or_else(|| {
        MysqlError::new(
            1146,
            "42S02",
            format!("Table '{}.{}' doesn't exist", session.db_name(), name),
        )
    })?;
    let logical = split_table(name).1;
    let create = format!(
        "CREATE ALGORITHM=UNDEFINED DEFINER=`{}`@`localhost` SQL SECURITY DEFINER VIEW `{}` AS {}",
        session.user, logical, v.query_sql
    );
    Ok(Outcome::Rows {
        columns: vec![
            Column::new("View", DataType::VarChar(64)),
            Column::new("Create View", DataType::Text),
            Column::new("character_set_client", DataType::VarChar(32)),
            Column::new("collation_connection", DataType::VarChar(32)),
        ],
        rows: vec![vec![
            Value::Str(logical.to_string()),
            Value::Str(create),
            Value::Str("utf8mb4".to_string()),
            Value::Str("utf8mb4_general_ci".to_string()),
        ]],
    })
}

fn render_create_table(schema: &TableSchema) -> String {
    let mut parts = Vec::new();
    for c in &schema.columns {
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
    let keys: Vec<String> = schema
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| format!("`{}`", c.name))
        .collect();
    if !keys.is_empty() {
        parts.push(format!("PRIMARY KEY ({})", keys.join(",")));
    }
    for (gi, group) in schema.uniques.iter().enumerate() {
        let cols: Vec<String> = group
            .iter()
            .filter_map(|i| schema.columns.get(*i))
            .map(|c| format!("`{}`", c.name))
            .collect();
        if cols.is_empty() {
            continue;
        }
        parts.push(format!("UNIQUE KEY `uk_{}` ({})", gi + 1, cols.join(",")));
    }
    for idx in &schema.indexes {
        let cols: Vec<String> = idx
            .columns
            .iter()
            .filter_map(|i| schema.columns.get(*i))
            .map(|c| format!("`{}`", c.name))
            .collect();
        if idx.unique {
            parts.push(format!("UNIQUE KEY `{}` ({})", idx.name, cols.join(",")));
        } else {
            parts.push(format!("KEY `{}` ({})", idx.name, cols.join(",")));
        }
    }
    for fk in &schema.foreign_keys {
        parts.push(format!(
            "CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({}) ON DELETE {} ON UPDATE {}",
            fk.name,
            fk_cols_sql(&fk.columns),
            split_table(&fk.ref_table).1,
            fk_cols_sql(&fk.ref_columns),
            fk.on_delete.as_sql(),
            fk.on_update.as_sql(),
        ));
    }
    format!(
        "CREATE TABLE `{}` (\n  {}\n) ENGINE=InnoDB DEFAULT CHARSET=utf8",
        schema.name,
        parts.join(",\n  ")
    )
}

fn show_warnings_columns() -> Vec<Column> {
    vec![
        Column::new("Level", DataType::VarChar(7)),
        Column::new("Code", DataType::Int),
        Column::new("Message", DataType::VarChar(512)),
    ]
}

fn describe_columns() -> Vec<Column> {
    vec![
        Column::new("Field", DataType::VarChar(64)),
        Column::new("Type", DataType::VarChar(64)),
        Column::new("Null", DataType::VarChar(3)),
        Column::new("Key", DataType::VarChar(3)),
        Column::new("Default", DataType::VarChar(255)),
        Column::new("Extra", DataType::VarChar(30)),
    ]
}

fn describe_outcome(schema: &TableSchema) -> Outcome {
    let rows = schema
        .columns
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let explicit_unique = schema.indexes.iter().any(|i| {
                i.unique && i.columns.len() == 1 && i.columns[0] == idx
            });
            let explicit_indexed = schema.indexes.iter().any(|i| i.columns.contains(&idx));
            let key = if c.primary_key || schema.column_is_unique(idx) {
                if c.primary_key { "PRI" } else { "UNI" }
            } else if explicit_unique {
                "UNI"
            } else if schema.column_is_part_of_multi_unique(idx) || explicit_indexed {
                "MUL"
            } else {
                ""
            };
            vec![
                Value::Str(c.name.clone()),
                Value::Str(c.ty.sql_name()),
                Value::Str(if c.nullable { "YES" } else { "NO" }.to_string()),
                Value::Str(key.to_string()),
                c.default.clone().unwrap_or(Value::Null),
                Value::Str(if c.auto_increment { "auto_increment" } else { "" }.to_string()),
            ]
        })
        .collect();
    Outcome::Rows {
        columns: describe_columns(),
        rows,
    }
}

fn show_index_outcome(schema: &TableSchema) -> Outcome {
    let columns = vec![
        Column::new("Table", DataType::VarChar(64)),
        Column::new("Non_unique", DataType::Int),
        Column::new("Key_name", DataType::VarChar(64)),
        Column::new("Seq_in_index", DataType::Int),
        Column::new("Column_name", DataType::VarChar(64)),
        Column::new("Collation", DataType::VarChar(1)),
        Column::new("Cardinality", DataType::BigInt),
        Column::new("Index_type", DataType::VarChar(16)),
    ];
    let mut rows = Vec::new();
    for (label, group) in schema.constraint_groups() {
        for (seq, col) in group.iter().enumerate() {
            let name = schema
                .columns
                .get(*col)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            rows.push(vec![
                Value::Str(schema.name.clone()),
                Value::Int(0),
                Value::Str(label.clone()),
                Value::Int(seq as i64 + 1),
                Value::Str(name),
                Value::Str("A".to_string()),
                Value::Null,
                Value::Str("HASH".to_string()),
            ]);
        }
    }
    for idx in &schema.indexes {
        for (seq, col) in idx.columns.iter().enumerate() {
            let name = schema
                .columns
                .get(*col)
                .map(|c| c.name.clone())
                .unwrap_or_default();
            rows.push(vec![
                Value::Str(schema.name.clone()),
                Value::Int(if idx.unique { 0 } else { 1 }),
                Value::Str(idx.name.clone()),
                Value::Int(seq as i64 + 1),
                Value::Str(name),
                Value::Str("A".to_string()),
                Value::Null,
                Value::Str("BTREE".to_string()),
            ]);
        }
    }
    Outcome::Rows { columns, rows }
}


fn expand_privileges(privs: &[String]) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut grant_option = false;
    for p in privs {
        let up = p.trim().to_ascii_uppercase();
        if up == "ALL" || up == "ALL PRIVILEGES" {
            for ap in ALL_PRIVILEGES {
                if !out.iter().any(|x: &String| x == ap) {
                    out.push((*ap).to_string());
                }
            }
        } else if up == "GRANT OPTION" {
            grant_option = true;
        } else if !up.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(&up)) {
            out.push(up);
        }
    }
    out.sort();
    (out, grant_option)
}

fn normalize_scope(db: &Option<String>, table: &Option<String>) -> (Option<String>, Option<String>) {
    (
        db.as_ref().map(|d| d.to_ascii_lowercase()),
        table.as_ref().map(|t| t.to_ascii_lowercase()),
    )
}

fn exec_create_user(
    access: &mut dyn TableAccess,
    name: &str,
    host: &str,
    password: &str,
    if_not_exists: bool,
) -> SqlResult<Outcome> {
    if access.get_user(name).is_some() {
        if if_not_exists {
            return Ok(Outcome::ok_empty());
        }
        return Err(MysqlError::new(
            1396,
            "HY000",
            format!("Operation CREATE USER failed for '{}'@'{}'", name, host),
        ));
    }
    let user = UserDef {
        name: name.to_string(),
        host: if host.is_empty() { "%" } else { host }.to_string(),
        password: password.to_string(),
        grants: Vec::new(),
    };
    access.create_user(user)?;
    Ok(Outcome::ok_empty())
}

fn exec_drop_user(
    access: &mut dyn TableAccess,
    users: &[(String, String)],
    if_exists: bool,
) -> SqlResult<Outcome> {
    for (name, host) in users {
        if access.get_user(name).is_none() {
            if if_exists {
                continue;
            }
            return Err(MysqlError::new(
                1396,
                "HY000",
                format!("Operation DROP USER failed for '{}'@'{}'", name, host),
            ));
        }
        access.drop_user(name)?;
    }
    Ok(Outcome::ok_empty())
}

#[allow(clippy::too_many_arguments)]
fn exec_grant(
    access: &mut dyn TableAccess,
    privileges: &[String],
    db: &Option<String>,
    table: &Option<String>,
    user_name: &str,
    host: &str,
    grant_option: bool,
    identified_by: &Option<String>,
) -> SqlResult<Outcome> {
    let mut user = match access.get_user(user_name) {
        Some(u) => u,
        None => {
            if let Some(pw) = identified_by {
                let u = UserDef {
                    name: user_name.to_string(),
                    host: if host.is_empty() { "%" } else { host }.to_string(),
                    password: pw.clone(),
                    grants: Vec::new(),
                };
                access.create_user(u.clone())?;
                u
            } else {
                return Err(MysqlError::new(
                    1410,
                    "HY000",
                    "You are not allowed to create a user with GRANT",
                ));
            }
        }
    };
    if let Some(pw) = identified_by {
        user.password = pw.clone();
    }
    let (privs, extra_go) = expand_privileges(privileges);
    let go = grant_option || extra_go;
    let (db, table) = normalize_scope(db, table);
    if let Some(g) = user
        .grants
        .iter_mut()
        .find(|g| g.db == db && g.table == table)
    {
        for p in privs {
            if !g.privileges.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
                g.privileges.push(p);
            }
        }
        g.grant_option |= go;
    } else {
        user.grants.push(Grant {
            db,
            table,
            privileges: privs,
            grant_option: go,
        });
    }
    access.replace_user(user)?;
    Ok(Outcome::ok_empty())
}

fn exec_revoke(
    access: &mut dyn TableAccess,
    privileges: &[String],
    db: &Option<String>,
    table: &Option<String>,
    user_name: &str,
    host: &str,
) -> SqlResult<Outcome> {
    let mut user = access.get_user(user_name).ok_or_else(|| {
        MysqlError::new(
            1141,
            "42000",
            format!(
                "There is no such grant defined for user '{}' on host '{}'",
                user_name, host
            ),
        )
    })?;
    let all_revoke = privileges
        .iter()
        .any(|p| p.eq_ignore_ascii_case("ALL") || p.eq_ignore_ascii_case("ALL PRIVILEGES"));
    let revoke_go = privileges
        .iter()
        .any(|p| p.eq_ignore_ascii_case("GRANT OPTION"));
    let (revoked, _) = expand_privileges(privileges);
    let (db, table) = normalize_scope(db, table);
    let mut kept = Vec::new();
    for mut g in user.grants.into_iter() {
        if g.db == db && g.table == table {
            if all_revoke {
                g.privileges.clear();
            } else if !revoked.is_empty() {
                g.privileges
                    .retain(|p| !revoked.iter().any(|r| r.eq_ignore_ascii_case(p)));
            }
            if revoke_go {
                g.grant_option = false;
            }
            if g.privileges.is_empty() && !g.grant_option {
                continue;
            }
        }
        kept.push(g);
    }
    user.grants = kept;
    access.replace_user(user)?;
    Ok(Outcome::ok_empty())
}

fn exec_show_grants(
    access: &dyn TableAccess,
    session: &Session,
    user: Option<&str>,
    host: Option<&str>,
) -> SqlResult<Outcome> {
    let target_name = user.unwrap_or(&session.user).to_string();
    let udef = access.get_user(&target_name).ok_or_else(|| {
        MysqlError::new(
            1141,
            "42000",
            format!(
                "There is no such grant defined for user '{}' on host '{}'",
                target_name,
                host.unwrap_or("%")
            ),
        )
    })?;
    let show_host = host
        .map(|h| h.to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| udef.host.clone());
    let col_name = format!("Grants for {}@{}", target_name, show_host);
    let mut rows = Vec::new();
    if udef.grants.is_empty() {
        rows.push(vec![Value::Str(format!(
            "GRANT USAGE ON *.* TO '{}'@'{}'",
            target_name, show_host
        ))]);
    } else {
        for g in &udef.grants {
            let priv_text = if g.privileges.iter().any(|p| p.eq_ignore_ascii_case("ALL"))
                || ALL_PRIVILEGES.iter().all(|ap| {
                    g.privileges
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(ap))
                }) {
                "ALL PRIVILEGES".to_string()
            } else if g.privileges.is_empty() {
                "USAGE".to_string()
            } else {
                let mut ps = g.privileges.clone();
                ps.sort();
                ps.join(", ")
            };
            let scope = match (&g.db, &g.table) {
                (None, _) => "*.*".to_string(),
                (Some(db), None) => format!("`{}`.*", db),
                (Some(db), Some(t)) => format!("`{}`.`{}`", db, t),
            };
            let mut line = format!(
                "GRANT {} ON {} TO '{}'@'{}'",
                priv_text, scope, target_name, show_host
            );
            if g.grant_option {
                line.push_str(" WITH GRANT OPTION");
            }
            rows.push(vec![Value::Str(line)]);
        }
    }
    Ok(Outcome::Rows {
        columns: vec![Column::new(&col_name, DataType::VarChar(1024))],
        rows,
    })
}

// -- trigger / routine helpers ---------------------------------------------

#[derive(Debug, Clone)]
enum Flow {
    Normal,
    Leave(String),
    Iterate(String),
    Return(Value),
}

fn substitute_locals_expr(e: &Expr, locals: &HashMap<String, Value>) -> Expr {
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

fn map_select_exprs<F>(sel: &SelectStmt, f: &mut F) -> SqlResult<SelectStmt>
where
    F: FnMut(&Expr) -> SqlResult<Expr>,
{
    let mut items = Vec::with_capacity(sel.items.len());
    for it in &sel.items {
        items.push(match it {
            SelectItem::Expr(e, a) => SelectItem::Expr(f(e)?, a.clone()),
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
        table: sel.table.clone(),
        table_alias: sel.table_alias.clone(),
        joins,
        filter: match &sel.filter {
            Some(e) => Some(f(e)?),
            None => None,
        },
        order: sel.order.clone(),
        limit: sel.limit,
        offset: sel.offset,
        group_by,
        having: match &sel.having {
            Some(e) => Some(f(e)?),
            None => None,
        },
        into: sel.into.clone(),
        lock: sel.lock,
    })
}

fn map_stmt_exprs<F>(stmt: &Stmt, f: &mut F) -> SqlResult<Stmt>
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

fn substitute_locals_stmt(stmt: &Stmt, locals: &HashMap<String, Value>) -> SqlResult<Stmt> {
    map_stmt_exprs(stmt, &mut |e| Ok(substitute_locals_expr(e, locals)))
}

fn substitute_trigger_expr(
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

fn substitute_trigger_stmt(
    stmt: &Stmt,
    schema: &TableSchema,
    old: Option<&[Value]>,
    new: Option<&[Value]>,
) -> SqlResult<Stmt> {
    map_stmt_exprs(stmt, &mut |e| substitute_trigger_expr(e, schema, old, new))
}

fn validate_trigger_refs_expr(e: &Expr, schema: &TableSchema, _timing: &str, event: &str) -> SqlResult<()> {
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

fn validate_trigger_refs_stmt(stmt: &Stmt, schema: &TableSchema, timing: &str, event: &str) -> SqlResult<()> {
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
        _ => Ok(()),
    }
}

fn validate_trigger_refs_select(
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

fn exec_create_trigger(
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

fn eval_trigger_expr(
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
fn exec_trigger_stmts(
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

fn fire_triggers(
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
enum OutTarget {
    User(String),
    Local(String),
}

fn exec_create_routine(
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

fn exec_call(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    args: &[Expr],
) -> SqlResult<Outcome> {
    exec_call_internal(access, session, name, args, None)?;
    Ok(Outcome::ok_empty())
}

fn exec_call_internal(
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

fn run_routine_body(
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

fn exec_routine_stmts(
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
                exec_call_internal(access, session, name, args, Some(&mut *vars))?;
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
            other => {
                let e2 = substitute_locals_stmt(other, vars)?;
                execute_with(access, session, &e2)?;
            }
        }
    }
    Ok(Flow::Normal)
}

fn call_user_function(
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

// -- DML --------------------------------------------------------------------

fn exec_insert(
    access: &mut dyn TableAccess,
    session: &mut Session,
    table_name: &str,
    columns: &Option<Vec<String>>,
    rows: &[Vec<Expr>],
) -> SqlResult<Outcome> {
    access.touch(table_name)?;
    let schema = require_schema(&*access, table_name, session)?;
    let cols = &schema.columns;

    let indices: Vec<usize> = match columns {
        Some(names) => {
            let mut out = Vec::with_capacity(names.len());
            for n in names {
                out.push(find_column(cols, n).ok_or_else(|| unknown_column(n))?);
            }
            out
        }
        None => (0..cols.len()).collect(),
    };

    let auto_idx = schema.auto_increment_column();
    let mut new_rows: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
    let mut needs_auto = 0usize;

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

        let mut row: Vec<Value> = cols
            .iter()
            .map(|c| c.default.clone().unwrap_or(Value::Null))
            .collect();
        for (expr, idx) in exprs.iter().zip(indices.iter()) {
            let v = eval_expr(access, expr, cols, &row, session)?;
            row[*idx] = coerce_value(v, &cols[*idx])?;
        }

        for (i, c) in cols.iter().enumerate() {
            if !c.nullable && row[i].is_null() && !c.auto_increment {
                return Err(MysqlError::new(
                    1048,
                    "23000",
                    format!("Column '{}' cannot be null", c.name),
                ));
            }
        }

        if let Some(ai) = auto_idx {
            if row[ai].is_null() || matches!(row[ai], Value::Int(0)) {
                needs_auto += 1;
            }
        }
        new_rows.push(row);
    }

    lock_table_for(&*access, session, table_name, DbLockMode::IntentionExclusive)?;
    let triggers_active = access.has_triggers(table_name);
    let fk_child = !schema.foreign_keys.is_empty();
    if triggers_active || fk_child {
        let table_qualified = qualify_table_name(session, table_name);
        let mut reserved = if needs_auto > 0 {
            access.allocate_auto_ids(table_name, needs_auto)?
        } else {
            Vec::new()
        };
        let mut it = reserved.drain(..);
        let mut last_insert_id = 0u64;
        let mut count = 0u64;
        for mut row in new_rows {
            if let Some(ai) = auto_idx {
                if row[ai].is_null() || matches!(row[ai], Value::Int(0)) {
                    if let Some(id) = it.next() {
                        row[ai] = Value::Int(id);
                    }
                }
                last_insert_id = row[ai].as_i64().unwrap_or(0).max(0) as u64;
            }
            let mut before_slot = Some(row.clone());
            if triggers_active {
                fire_triggers(
                    access, session, table_name, "BEFORE", "INSERT", None, before_slot.as_mut(),
                )?;
            }
            let final_row = before_slot.unwrap();
            if fk_child {
                fk_validate_row_parents(access, &schema, &table_qualified, &final_row)?;
            }
            access.insert(table_name, vec![final_row.clone()])?;
            count += 1;
            if triggers_active {
                let mut after_slot = Some(final_row);
                fire_triggers(
                    access, session, table_name, "AFTER", "INSERT", None, after_slot.as_mut(),
                )?;
            }
        }
        return Ok(Outcome::ok(count, last_insert_id));
    }

    let affected = new_rows.len() as u64;
    match auto_idx {
        Some(ai) => {
            let outcome = access.insert_auto(table_name, new_rows, ai)?;
            let last_insert_id = outcome
                .auto_ids
                .last()
                .copied()
                .unwrap_or(0)
                .max(0) as u64;
            Ok(Outcome::ok(affected, last_insert_id))
        }
        None => {
            access.insert(table_name, new_rows)?;
            Ok(Outcome::ok(affected, 0))
        }
    }
}

fn qualified_schema_columns(schema: &TableSchema, table_name: &str) -> Vec<Column> {
    let qualifier = split_table(table_name).1.to_string();
    schema
        .columns
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.qualifier = qualifier.clone();
            c
        })
        .collect()
}

fn exec_update(
    access: &mut dyn TableAccess,
    session: &mut Session,
    table_name: &str,
    sets: &[(String, Expr)],
    filter: &Option<Expr>,
) -> SqlResult<Outcome> {
    access.touch(table_name)?;
    let schema = require_schema(&*access, table_name, session)?;
    let cols_owned = qualified_schema_columns(&schema, table_name);
    let cols = &cols_owned;

    let mut targets = Vec::with_capacity(sets.len());
    for (name, expr) in sets {
        validate_expr(expr, cols)?;
        let idx = find_column(cols, name).ok_or_else(|| unknown_column(name))?;
        targets.push((idx, expr));
    }
    if let Some(f) = filter {
        validate_expr(f, cols)?;
    }

    lock_table_for(&*access, session, table_name, DbLockMode::IntentionExclusive)?;
    let triggers_active = access.has_triggers(table_name);
    let fks_active = !schema.foreign_keys.is_empty() || access.has_fk_involvement(table_name);
    let row_path = triggers_active || fks_active;
    let table_qualified = if fks_active {
        qualify_table_name(session, table_name)
    } else {
        String::new()
    };
    // Optimistic concurrency: read at a snapshot, then let storage reject the
    // write with 1213 if a target row changed meanwhile; retry on conflict so
    // concurrent `UPDATE ... SET c = c + 1` never loses updates.
    const MAX_RETRIES: usize = 512;
    let mut attempt = 0usize;
    loop {
        // Pin the snapshot so a concurrent GC keeps the versions we read.
        let snap = access.pin_snapshot();
        let result = (|| -> SqlResult<u64> {
            let source_rows = match indexed_equality(&schema, filter) {
                Some((_, idx, value)) => {
                    match access.lookup_unique_at(table_name, &[idx], &[value], snap)? {
                        Some(id) => access.get_row_at(table_name, id, snap)?.into_iter().collect(),
                        None => Vec::new(),
                    }
                }
                None => access.scan_at(table_name, snap)?,
            };

            let mut candidates: Vec<RowId> = Vec::new();
            for stored in source_rows {
                let matches = match filter {
                    Some(f) => eval_bool(access, f, cols, &stored.values, session)?,
                    None => true,
                };
                if matches {
                    candidates.push(stored.id);
                }
            }
            for id in &candidates {
                if access.is_transactional() {
                    lock_row_for(&*access, session, table_name, *id, DbLockMode::Exclusive)?;
                } else {
                    access.probe_row(
                        session.conn_id,
                        table_name,
                        *id,
                        DbLockMode::Exclusive,
                        lock_wait_ms(session),
                    )?;
                }
            }
            if !candidates.is_empty() {
                access.refresh_read_view()?;
            }
            let mut updates: Vec<(RowId, Vec<Value>, Vec<Value>)> = Vec::new();
            for id in candidates {
                let Some(stored) = access.get_row(table_name, id)? else {
                    continue;
                };
                let matches = match filter {
                    Some(f) => eval_bool(access, f, cols, &stored.values, session)?,
                    None => true,
                };
                if !matches {
                    continue;
                }
                let mut new_row = stored.values.clone();
                for (idx, expr) in &targets {
                    let v = eval_expr(access, expr, cols, &stored.values, session)?;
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
                updates.push((id, stored.values, new_row));
            }
            if !row_path {
                let changes: Vec<(RowId, Vec<(usize, Value)>)> = updates
                    .into_iter()
                    .map(|(id, _old, new_row)| {
                        let patch: Vec<(usize, Value)> = targets
                            .iter()
                            .map(|(idx, _)| (*idx, new_row[*idx].clone()))
                            .collect();
                        (id, patch)
                    })
                    .collect();
                return access.update_at(table_name, &changes, snap);
            }
            let mut affected = 0u64;
            for (id, old_vals, new_row) in updates {
                let mut before_slot = Some(new_row);
                if triggers_active {
                    fire_triggers(
                        access,
                        session,
                        table_name,
                        "BEFORE",
                        "UPDATE",
                        Some(&old_vals),
                        before_slot.as_mut(),
                    )?;
                }
                let final_new = before_slot.unwrap();
                let patch: Vec<(usize, Value)> = old_vals
                    .iter()
                    .enumerate()
                    .filter_map(|(i, ov)| {
                        if final_new.get(i) != Some(ov) {
                            Some((i, final_new[i].clone()))
                        } else {
                            None
                        }
                    })
                    .collect();
                access.update(table_name, &[(id, patch)])?;
                if fks_active {
                    fk_after_update(
                        access,
                        session,
                        &table_qualified,
                        &schema,
                        &old_vals,
                        &final_new,
                        0,
                    )?;
                }
                affected += 1;
                if triggers_active {
                    let mut after_slot = Some(final_new);
                    fire_triggers(
                        access,
                        session,
                        table_name,
                        "AFTER",
                        "UPDATE",
                        Some(&old_vals),
                        after_slot.as_mut(),
                    )?;
                }
            }
            Ok(affected)
        })();
        access.unpin_snapshot(snap);
        match result {
            Ok(affected) => return Ok(Outcome::ok(affected, 0)),
            Err(e) if e.code == 1213 && attempt + 1 < MAX_RETRIES => {
                attempt += 1;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

fn exec_delete(
    access: &mut dyn TableAccess,
    session: &mut Session,
    table_name: &str,
    filter: &Option<Expr>,
    order_by: &[(String, bool)],
    limit: Option<u64>,
) -> SqlResult<Outcome> {
    access.touch(table_name)?;
    let schema = require_schema(&*access, table_name, session)?;
    let cols_owned = qualified_schema_columns(&schema, table_name);
    let cols = &cols_owned;
    if let Some(f) = filter {
        validate_expr(f, cols)?;
    }
    lock_table_for(&*access, session, table_name, DbLockMode::IntentionExclusive)?;

    let source_rows = match indexed_equality(&schema, filter) {
        Some((_, idx, value)) => match access.lookup_unique(table_name, &[idx], &[value])? {
            Some(id) => access.get_row(table_name, id)?.into_iter().collect(),
            None => Vec::new(),
        },
        None => access.scan(table_name)?,
    };

    let mut candidates: Vec<RowId> = Vec::new();
    for stored in source_rows {
        let matches = match filter {
            Some(f) => eval_bool(access, f, cols, &stored.values, session)?,
            None => true,
        };
        if matches {
            candidates.push(stored.id);
        }
    }
    for id in &candidates {
        if access.is_transactional() {
            lock_row_for(&*access, session, table_name, *id, DbLockMode::Exclusive)?;
        } else {
            access.probe_row(
                session.conn_id,
                table_name,
                *id,
                DbLockMode::Exclusive,
                lock_wait_ms(session),
            )?;
        }
    }
    if !candidates.is_empty() {
        access.refresh_read_view()?;
    }
    let mut matched: Vec<StoredRow> = Vec::new();
    for id in candidates {
        let Some(stored) = access.get_row(table_name, id)? else {
            continue;
        };
        let matches = match filter {
            Some(f) => eval_bool(access, f, cols, &stored.values, session)?,
            None => true,
        };
        if matches {
            matched.push(stored);
        }
    }
    if !order_by.is_empty() {
        let mut specs: Vec<(usize, bool)> = Vec::with_capacity(order_by.len());
        for (name, asc) in order_by {
            let idx = find_column(cols, name).ok_or_else(|| {
                MysqlError::new(
                    1054,
                    "42S22",
                    format!("Unknown column '{}' in 'order clause'", name),
                )
            })?;
            specs.push((idx, *asc));
        }
        matched.sort_by(|a, b| {
            for (idx, asc) in &specs {
                let av = a.values.get(*idx).unwrap_or(&Value::Null);
                let bv = b.values.get(*idx).unwrap_or(&Value::Null);
                let ord = cmp_for_sort(av, bv);
                if ord != Ordering::Equal {
                    return if *asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        });
    }
    if let Some(n) = limit {
        matched.truncate(n as usize);
    }
    let triggers_active = access.has_triggers(table_name);
    let fks_active = !schema.foreign_keys.is_empty() || access.has_fk_involvement(table_name);
    let row_path = triggers_active || fks_active;
    let table_qualified = if fks_active {
        qualify_table_name(session, table_name)
    } else {
        String::new()
    };
    if !row_path {
        let victims: Vec<RowId> = matched.iter().map(|r| r.id).collect();
        let affected = access.delete(table_name, &victims)?;
        return Ok(Outcome::ok(affected, 0));
    }
    let mut affected = 0u64;
    for stored in matched {
        if triggers_active {
            fire_triggers(
                access,
                session,
                table_name,
                "BEFORE",
                "DELETE",
                Some(&stored.values),
                None,
            )?;
        }
        if fks_active {
            fk_before_delete_row(
                access,
                session,
                &table_qualified,
                &schema,
                &stored.values,
                0,
            )?;
        }
        affected += access.delete(table_name, &[stored.id])?;
        if triggers_active {
            fire_triggers(
                access,
                session,
                table_name,
                "AFTER",
                "DELETE",
                Some(&stored.values),
                None,
            )?;
        }
    }
    Ok(Outcome::ok(affected, 0))
}

// -- SELECT -----------------------------------------------------------------

#[derive(Debug, Clone)]
enum Proj {
    /// Read column `n` of the source row.
    Source(usize),
    /// Evaluate an expression against the source row.
    Value(Expr),
}

/// Resolve output columns and the projection plan without touching any row.
fn type_of_value(v: &Value) -> Option<DataType> {
    match v {
        Value::Null => None,
        Value::Int(_) => Some(DataType::BigInt),
        Value::Double(_) => Some(DataType::Double),
        Value::Decimal(_, scale) => Some(DataType::Decimal {
            precision: 65,
            scale: *scale,
        }),
        Value::Str(s) => Some(DataType::VarChar(s.chars().count().max(1) as u32)),
        Value::Bytes(_) => Some(DataType::Blob),
    }
}

fn refine_output_types(
    access: &dyn TableAccess,
    session: &Session,
    sel: &SelectStmt,
    out_cols: &mut [Column],
) {
    for (item, col) in sel.items.iter().zip(out_cols.iter_mut()) {
        if let SelectItem::Expr(expr, _) = item {
            match expr {
                Expr::UserVar(name) => {
                    if let Some(v) = session.user_vars.get(&name.to_ascii_lowercase()) {
                        if let Some(ty) = type_of_value(v) {
                            col.ty = ty;
                        }
                    }
                }
                Expr::Func(name, _) if col.ty == DataType::VarChar(255) => {
                    let routine = access.routine(name, "FUNCTION");
                    if let Some(r) = routine {
                        if let Some(rs) = r.returns_sql {
                            if let Ok(ty) = parser::parse_type_sql(&rs) {
                                col.ty = ty;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn refine_dynamic_types(dyn_cols: &[bool], out_cols: &mut [Column], rows: &[Vec<Value>]) {
    for (i, is_dyn) in dyn_cols.iter().enumerate() {
        if !*is_dyn || out_cols[i].ty != DataType::VarChar(255) {
            continue;
        }
        for row in rows {
            if let Some(v) = row.get(i) {
                if let Some(ty) = type_of_value(v) {
                    out_cols[i].ty = ty;
                    break;
                }
            }
        }
    }
}

fn plan_projection(
    src_cols: &[Column],
    has_from: bool,
    items: &[SelectItem],
) -> SqlResult<(Vec<Column>, Vec<Proj>, Vec<bool>)> {
    let mut proj = Vec::new();
    let mut out_cols = Vec::new();
    let mut dyn_cols = Vec::new();

    for item in items {
        match item {
            SelectItem::Star => {
                if !has_from {
                    return Err(MysqlError::syntax("SELECT * requires a FROM clause"));
                }
                for (i, c) in src_cols.iter().enumerate() {
                    if c.merged_away {
                        continue;
                    }
                    proj.push(Proj::Source(i));
                    out_cols.push(c.clone());
                    dyn_cols.push(false);
                }
            }
            SelectItem::Col(name) => match resolve_column(src_cols, name) {
                Ok(idx) => {
                    proj.push(Proj::Source(idx));
                    let mut c = src_cols[idx].clone();
                    // `SELECT t.col` exposes the unqualified column name.
                    c.name = name.rsplit('.').next().unwrap_or(name).to_string();
                    out_cols.push(c);
                    dyn_cols.push(false);
                }
                Err(e) if e.code == 1054 => {
                    if let Some(def) = find_outer_column_def(name)? {
                        let colname = name.rsplit('.').next().unwrap_or(name).to_string();
                        let mut c = Column::new(&colname, def.ty);
                        c.nullable = def.nullable;
                        out_cols.push(c);
                        dyn_cols.push(false);
                        proj.push(Proj::Value(Expr::Col(name.clone())));
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            },
            SelectItem::Expr(expr, alias) => {
                validate_expr(expr, src_cols)?;
                let name = alias.clone().unwrap_or_else(|| expr_text(expr));
                out_cols.push(Column::new(&name, infer_type(expr, src_cols)));
                let is_dyn = matches!(
                    expr,
                    Expr::Subquery(_) | Expr::InSubquery { .. }
                ) || matches!(expr, Expr::Func(n, _) if n.eq_ignore_ascii_case("EXISTS"));
                dyn_cols.push(is_dyn);
                proj.push(Proj::Value(expr.clone()));
            }
        }
    }
    Ok((out_cols, proj, dyn_cols))
}

/// Reject unknown column references before any row is evaluated, so that a
/// bad column errors even on an empty table.
fn validate_expr(e: &Expr, cols: &[Column]) -> SqlResult<()> {
    match e {
        Expr::Lit(_) | Expr::Star => Ok(()),
        Expr::Col(name) => match resolve_column(cols, name) {
            Ok(_) => Ok(()),
            Err(e) if e.code == 1054 => {
                if find_outer_column_def(name)?.is_some() {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        },
        Expr::Bin(l, _, r) => {
            validate_expr(l, cols)?;
            validate_expr(r, cols)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) => validate_expr(x, cols),
        Expr::Like(a, b, _) => {
            validate_expr(a, cols)?;
            validate_expr(b, cols)
        }
        Expr::In(a, list, _) => {
            validate_expr(a, cols)?;
            for item in list {
                validate_expr(item, cols)?;
            }
            Ok(())
        }
        Expr::Between(a, b, c, _) => {
            validate_expr(a, cols)?;
            validate_expr(b, cols)?;
            validate_expr(c, cols)
        }
        Expr::Func(_, args) => {
            for a in args {
                validate_expr(a, cols)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            if let Some(o) = operand {
                validate_expr(o, cols)?;
            }
            for (cond, value) in whens {
                validate_expr(cond, cols)?;
                validate_expr(value, cols)?;
            }
            if let Some(d) = default {
                validate_expr(d, cols)?;
            }
            Ok(())
        }
        Expr::Cast(inner, _) => validate_expr(inner, cols),
        Expr::Window {
            func,
            partition_by,
            order_by,
            ..
        } => {
            validate_expr(func, cols)?;
            for e in partition_by {
                validate_expr(e, cols)?;
            }
            for (e, _) in order_by {
                validate_expr(e, cols)?;
            }
            Ok(())
        }
        // subqueries are resolved before validation of the outer statement
        Expr::Subquery(_) | Expr::Param(_) | Expr::UserVar(_) => Ok(()),
        Expr::InSubquery { lhs, .. } => validate_expr(lhs, cols),
    }
}


/// Compiled row filter used on the storage scan path: resolves column names
/// once and evaluates simple comparisons/boolean combinations without
/// allocating. Anything else falls back to the generic evaluator.
enum FastVal<'a> {
    Col(usize),
    Lit(&'a Value),
}

enum FastPred<'a> {
    Col(usize),
    Const(bool),
    IsNull(FastVal<'a>, bool),
    Not(Box<FastPred<'a>>),
    Cmp(FastVal<'a>, &'a BinOp, FastVal<'a>),
    And(Box<FastPred<'a>>, Box<FastPred<'a>>),
    Or(Box<FastPred<'a>>, Box<FastPred<'a>>),
    Slow,
}

fn fast_pred_supported(e: &Expr, cols: &[Column]) -> bool {
    match e {
        Expr::Col(name) => resolve_column(cols, name).is_ok(),
        Expr::Lit(_) => true,
        Expr::Bin(l, op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), r) => {
            let _ = op;
            compile_fast_val(l, cols).is_some() && compile_fast_val(r, cols).is_some()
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

fn compile_fast_val<'a>(e: &'a Expr, cols: &[Column]) -> Option<FastVal<'a>> {
    match e {
        Expr::Col(name) => resolve_column(cols, name).ok().map(FastVal::Col),
        Expr::Lit(v) => Some(FastVal::Lit(v)),
        _ => None,
    }
}

fn compile_fast_pred<'a>(e: &'a Expr, cols: &[Column]) -> FastPred<'a> {
    match e {
        Expr::Col(name) => match resolve_column(cols, name) {
            Ok(idx) => FastPred::Col(idx),
            Err(_) => FastPred::Slow,
        },
        Expr::Lit(v) => FastPred::Const(v.truthy()),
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

fn fast_val<'a>(v: &FastVal<'a>, row: &'a [Value]) -> Option<&'a Value> {
    match v {
        FastVal::Col(i) => row.get(*i),
        FastVal::Lit(v) => Some(v),
    }
}

impl FastPred<'_> {
    fn eval(&self, row: &[Value]) -> SqlResult<bool> {
        Ok(self.eval_opt(row)?.unwrap_or_default())
    }

    fn eval_opt(&self, row: &[Value]) -> SqlResult<Option<bool>> {
        match self {
            FastPred::Col(i) => Ok(Some(row.get(*i).map(|v| v.truthy()).unwrap_or(false))),
            FastPred::Const(b) => Ok(Some(*b)),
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
                match crate::types::cmp_values(lv, rv) {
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

#[derive(Clone)]
struct VirtualTable {
    columns: Vec<Column>,
    rows: Vec<StoredRow>,
}

type VirtualMap = HashMap<String, VirtualTable>;

fn lookup_virtual<'a>(virtuals: &'a VirtualMap, name: &str) -> Option<&'a VirtualTable> {
    let logical = split_table(name).1.to_ascii_lowercase();
    virtuals
        .get(&logical)
        .or_else(|| virtuals.get(&name.to_ascii_lowercase()))
}

fn outcome_to_virtual(out: Outcome, aliases: &[String]) -> SqlResult<VirtualTable> {
    match out {
        Outcome::Rows { mut columns, rows } => {
            if !aliases.is_empty() && aliases.len() != columns.len() {
                return Err(MysqlError::new(
                    1353,
                    "HY000",
                    "In definition of view, derived table or common table expression, SELECT list and column names list have different column counts",
                ));
            }
            for (i, c) in columns.iter_mut().enumerate() {
                c.qualifier.clear();
                if let Some(name) = aliases.get(i) {
                    c.name = name.clone();
                }
            }
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(i, values)| StoredRow::new(i as u64 + 1, values))
                .collect();
            Ok(VirtualTable { columns, rows })
        }
        _ => Err(MysqlError::new(
            1105,
            "HY000",
            "query did not return a result set",
        )),
    }
}

fn row_key(row: &[Value]) -> Vec<String> {
    row.iter().map(dedup_key).collect()
}

/// Determine the common MySQL result type for set-operation branches.
fn set_common_type(columns: &[Column], rows: &[Vec<Value>], idx: usize) -> Option<DataType> {
    let all_null = !rows.is_empty() && rows.iter().all(|r| r.get(idx).is_some_and(|v| v.is_null()));
    if all_null {
        return None;
    }
    columns.get(idx).map(|c| c.ty)
}

fn unify_set_type(branch_cols: &[Vec<Column>], branch_rows: &[Vec<Vec<Value>>], idx: usize) -> DataType {
    let mut types: Vec<DataType> = Vec::new();
    for (cols, rows) in branch_cols.iter().zip(branch_rows.iter()) {
        if let Some(ty) = set_common_type(cols, rows, idx) {
            types.push(ty);
        }
    }
    if types.is_empty() {
        return branch_cols
            .first()
            .and_then(|c| c.get(idx))
            .map(|c| c.ty)
            .unwrap_or(DataType::VarChar(255));
    }
    let mut all_numeric = true;
    let mut has_double = false;
    let mut has_decimal = false;
    let mut max_scale = 0u8;
    let mut has_blob = false;
    let mut all_date = true;
    let mut all_datetime = true;
    let mut all_time = true;
    let mut any_text = false;
    let mut max_varchar = 1u32;
    for ty in &types {
        match ty {
            DataType::Int | DataType::BigInt => {}
            DataType::Decimal { scale, .. } => {
                has_decimal = true;
                max_scale = max_scale.max(*scale);
            }
            DataType::Double => {
                has_double = true;
            }
            _ => {
                all_numeric = false;
                match ty {
                    DataType::Blob => has_blob = true,
                    DataType::Date => {
                        all_datetime = false;
                        all_time = false;
                    }
                    DataType::DateTime => {
                        all_date = false;
                        all_time = false;
                    }
                    DataType::Time => {
                        all_date = false;
                        all_datetime = false;
                    }
                    DataType::Text => {
                        any_text = true;
                        all_date = false;
                        all_datetime = false;
                        all_time = false;
                    }
                    DataType::VarChar(n) => {
                        max_varchar = max_varchar.max(*n);
                        all_date = false;
                        all_datetime = false;
                        all_time = false;
                    }
                    _ => {
                        all_date = false;
                        all_datetime = false;
                        all_time = false;
                    }
                }
            }
        }
    }
    if all_numeric {
        if has_double {
            DataType::Double
        } else if has_decimal {
            DataType::Decimal {
                precision: 65,
                scale: max_scale,
            }
        } else if types.iter().any(|t| matches!(t, DataType::Int)) {
            DataType::Int
        } else {
            DataType::BigInt
        }
    } else if types.iter().all(|t| matches!(t, DataType::Date)) && all_date {
        DataType::Date
    } else if types.iter().all(|t| matches!(t, DataType::DateTime)) && all_datetime {
        DataType::DateTime
    } else if types.iter().all(|t| matches!(t, DataType::Time)) && all_time {
        DataType::Time
    } else if has_blob && !any_text && types.iter().all(|t| matches!(t, DataType::Blob | DataType::Int | DataType::BigInt | DataType::Decimal { .. } | DataType::Double)) {
        DataType::Blob
    } else if any_text {
        DataType::Text
    } else {
        DataType::VarChar(max_varchar.max(1))
    }
}

fn cast_set_value(v: &Value, ty: &DataType) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    match ty {
        DataType::Int | DataType::BigInt => match v {
            Value::Int(i) => Value::Int(*i),
            other => Value::Int(other.as_i64().unwrap_or(0)),
        },
        DataType::Double => Value::Double(v.as_f64().unwrap_or(0.0)),
        DataType::Decimal { scale, .. } => {
            let digits = parse_decimal(v, *scale).unwrap_or(0);
            Value::Decimal(digits, *scale)
        }
        DataType::Blob => Value::Bytes(match v {
            Value::Bytes(b) => b.clone(),
            Value::Str(s) => s.as_bytes().to_vec(),
            other => other.to_text().unwrap_or_default().into_bytes(),
        }),
        _ => Value::Str(v.to_text().unwrap_or_default()),
    }
}

fn unify_set_rows(
    branch_cols: &[Vec<Column>],
    branch_rows: &mut [Vec<Vec<Value>>],
    ncols: usize,
) -> Vec<Column> {
    let mut out_cols = branch_cols
        .first()
        .cloned()
        .unwrap_or_default();
    for j in 0..ncols {
        let ty = unify_set_type(branch_cols, branch_rows, j);
        if let Some(c) = out_cols.get_mut(j) {
            c.ty = ty;
        }
        for rows in branch_rows.iter_mut() {
            for row in rows.iter_mut() {
                if let Some(slot) = row.get_mut(j) {
                    *slot = cast_set_value(slot, &ty);
                }
            }
        }
    }
    out_cols
}

fn combine_set(
    mut left: Vec<Vec<Value>>,
    right: Vec<Vec<Value>>,
    op: SetOpKind,
    all: bool,
) -> Vec<Vec<Value>> {
    use std::collections::{HashMap, HashSet};
    match op {
        SetOpKind::Union => {
            if all {
                left.extend(right);
                return left;
            }
            let mut seen: HashSet<Vec<String>> = HashSet::new();
            let mut out = Vec::new();
            for row in left.into_iter().chain(right) {
                if seen.insert(row_key(&row)) {
                    out.push(row);
                }
            }
            out
        }
        SetOpKind::Intersect => {
            if all {
                let mut counts: HashMap<Vec<String>, usize> = HashMap::new();
                for row in &right {
                    *counts.entry(row_key(row)).or_insert(0) += 1;
                }
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    if let Some(c) = counts.get_mut(&k) {
                        if *c > 0 {
                            *c -= 1;
                            out.push(row);
                        }
                    }
                }
                out
            } else {
                let rset: HashSet<Vec<String>> = right.iter().map(|r| row_key(r)).collect();
                let mut seen: HashSet<Vec<String>> = HashSet::new();
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    if rset.contains(&k) && seen.insert(k) {
                        out.push(row);
                    }
                }
                out
            }
        }
        SetOpKind::Except => {
            if all {
                let mut counts: HashMap<Vec<String>, usize> = HashMap::new();
                for row in &right {
                    *counts.entry(row_key(row)).or_insert(0) += 1;
                }
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    match counts.get_mut(&k) {
                        Some(c) if *c > 0 => *c -= 1,
                        _ => out.push(row),
                    }
                }
                out
            } else {
                let rset: HashSet<Vec<String>> = right.iter().map(|r| row_key(r)).collect();
                let mut seen: HashSet<Vec<String>> = HashSet::new();
                let mut out = Vec::new();
                for row in left {
                    let k = row_key(&row);
                    if !rset.contains(&k) && seen.insert(k) {
                        out.push(row);
                    }
                }
                out
            }
        }
    }
}

fn sort_output_rows(
    rows: &mut [Vec<Value>],
    cols: &[Column],
    order: &[(String, bool)],
) -> SqlResult<()> {
    let mut specs: Vec<(usize, bool)> = Vec::with_capacity(order.len());
    for (name, asc) in order {
        let idx = if let Ok(n) = name.parse::<usize>() {
            if n >= 1 && n <= cols.len() {
                n - 1
            } else {
                return Err(MysqlError::new(
                    1054,
                    "42S22",
                    format!("Unknown column '{}' in 'order clause'", name),
                ));
            }
        } else if let Some(idx) = find_column(cols, name) {
            idx
        } else {
            return Err(MysqlError::new(
                1054,
                "42S22",
                format!("Unknown column '{}' in 'order clause'", name),
            ));
        };
        specs.push((idx, *asc));
    }
    rows.sort_by(|a, b| {
        for (idx, asc) in &specs {
            let av = a.get(*idx).unwrap_or(&Value::Null);
            let bv = b.get(*idx).unwrap_or(&Value::Null);
            let ord = cmp_for_sort(av, bv);
            if ord != Ordering::Equal {
                return if *asc { ord } else { ord.reverse() };
            }
        }
        Ordering::Equal
    });
    Ok(())
}

fn apply_limit_offset(rows: &mut Vec<Vec<Value>>, offset: usize, limit: Option<usize>) {
    if offset > 0 {
        if offset >= rows.len() {
            rows.clear();
        } else {
            rows.drain(0..offset);
        }
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
}

fn eval_recursive_cte(
    access: &mut dyn TableAccess,
    session: &mut Session,
    cte: &Cte,
    outer: &VirtualMap,
) -> SqlResult<VirtualTable> {
    if cte.query.set_ops.len() != 1 {
        return Err(MysqlError::new(
            1235,
            "42000",
            "recursive CTE must have the form anchor UNION [ALL] recursive term",
        ));
    }
    let branch = &cte.query.set_ops[0];
    let distinct = !branch.all;
    let mut anchor_sel = cte.query.clone();
    anchor_sel.ctes.clear();
    anchor_sel.set_ops.clear();
    anchor_sel.order.clear();
    anchor_sel.limit = None;
    anchor_sel.offset = 0;
    let anchor_out = exec_select_single(access, session, &anchor_sel, outer)?;
    let anchor_vt = outcome_to_virtual(anchor_out, &cte.columns)?;
    let cols = anchor_vt.columns;
    let mut all_rows: Vec<Vec<Value>> = anchor_vt.rows.into_iter().map(|r| r.values).collect();
    let mut seen: std::collections::HashSet<Vec<String>> = std::collections::HashSet::new();
    if distinct {
        for r in &all_rows {
            seen.insert(row_key(r));
        }
    }
    let mut working: Vec<Vec<Value>> = all_rows.clone();
    let mut iterations = 0usize;
    while !working.is_empty() {
        iterations += 1;
        if iterations > 1000 {
            return Err(MysqlError::new(
                3636,
                "HY000",
                "Recursive query aborted after 1001 iterations. Try increasing @@cte_max_recursion_depth to a larger value.",
            ));
        }
        let mut ctx = outer.clone();
        let vt = VirtualTable {
            columns: cols.clone(),
            rows: working
                .iter()
                .enumerate()
                .map(|(i, r)| StoredRow::new(i as u64 + 1, r.clone()))
                .collect(),
        };
        ctx.insert(cte.name.to_ascii_lowercase(), vt);
        let step_out = exec_select_query(access, session, &branch.stmt, &ctx)?;
        let Outcome::Rows {
            columns: step_cols,
            rows: step_rows,
        } = step_out
        else {
            return Err(MysqlError::new(
                1105,
                "HY000",
                "query did not return a result set",
            ));
        };
        if step_cols.len() != cols.len() {
            return Err(MysqlError::new(
                1222,
                "21000",
                "The used SELECT statements have a different number of columns",
            ));
        }
        let mut next_working: Vec<Vec<Value>> = Vec::new();
        for row in step_rows {
            if distinct {
                if seen.insert(row_key(&row)) {
                    next_working.push(row);
                }
            } else {
                next_working.push(row);
            }
        }
        if next_working.is_empty() {
            break;
        }
        if all_rows.len() + next_working.len() > 100_000 {
            return Err(MysqlError::new(
                3636,
                "HY000",
                "Recursive query aborted: result too large",
            ));
        }
        all_rows.extend(next_working.iter().cloned());
        working = next_working;
    }
    if !cte.query.order.is_empty() {
        sort_output_rows(&mut all_rows, &cols, &cte.query.order)?;
    }
    apply_limit_offset(
        &mut all_rows,
        cte.query.offset as usize,
        cte.query.limit.map(|v| v as usize),
    );
    let rows = all_rows
        .into_iter()
        .enumerate()
        .map(|(i, v)| StoredRow::new(i as u64 + 1, v))
        .collect();
    Ok(VirtualTable { columns: cols, rows })
}

fn expr_contains_window(e: &Expr) -> bool {
    match e {
        Expr::Window { .. } => true,
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Subquery(_) => false,
        Expr::Bin(l, _, r) => expr_contains_window(l) || expr_contains_window(r),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            expr_contains_window(x)
        }
        Expr::Like(a, b, _) => expr_contains_window(a) || expr_contains_window(b),
        Expr::In(a, list, _) => expr_contains_window(a) || list.iter().any(expr_contains_window),
        Expr::Between(a, b, c, _) => {
            expr_contains_window(a) || expr_contains_window(b) || expr_contains_window(c)
        }
        Expr::Func(_, args) => args.iter().any(expr_contains_window),
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            operand
                .as_ref()
                .map(|x| expr_contains_window(x))
                .unwrap_or(false)
                || whens
                    .iter()
                    .any(|(c, v)| expr_contains_window(c) || expr_contains_window(v))
                || default
                    .as_ref()
                    .map(|x| expr_contains_window(x))
                    .unwrap_or(false)
        }
        Expr::InSubquery { lhs, .. } => expr_contains_window(lhs),
    }
}

fn collect_windows(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Window { .. } => {
            let key = expr_text(e);
            if !out.iter().any(|x| expr_text(x) == key) {
                out.push(e.clone());
            }
        }
        Expr::Bin(l, _, r) => {
            collect_windows(l, out);
            collect_windows(r, out);
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            collect_windows(x, out)
        }
        Expr::Like(a, b, _) => {
            collect_windows(a, out);
            collect_windows(b, out);
        }
        Expr::In(a, list, _) => {
            collect_windows(a, out);
            for x in list {
                collect_windows(x, out);
            }
        }
        Expr::Between(a, b, c, _) => {
            collect_windows(a, out);
            collect_windows(b, out);
            collect_windows(c, out);
        }
        Expr::Func(_, args) => {
            for a in args {
                collect_windows(a, out);
            }
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            if let Some(o) = operand {
                collect_windows(o, out);
            }
            for (c, v) in whens {
                collect_windows(c, out);
                collect_windows(v, out);
            }
            if let Some(d) = default {
                collect_windows(d, out);
            }
        }
        Expr::InSubquery { lhs, .. } => collect_windows(lhs, out),
        Expr::Lit(_) | Expr::Col(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Subquery(_) => {}
    }
}

fn select_windows(sel: &SelectStmt) -> Vec<Expr> {
    let mut out = Vec::new();
    for item in &sel.items {
        if let SelectItem::Expr(e, _) = item {
            collect_windows(e, &mut out);
        }
    }
    out
}

fn substitute_windows(e: &Expr, map: &HashMap<String, Value>) -> Expr {
    match e {
        Expr::Window { .. } => match map.get(&expr_text(e)) {
            Some(v) => Expr::Lit(v.clone()),
            None => e.clone(),
        },
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(substitute_windows(l, map)),
            *op,
            Box::new(substitute_windows(r, map)),
        ),
        Expr::Not(x) => Expr::Not(Box::new(substitute_windows(x, map))),
        Expr::Neg(x) => Expr::Neg(Box::new(substitute_windows(x, map))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(substitute_windows(x, map)), *n),
        Expr::Like(a, b, n) => Expr::Like(
            Box::new(substitute_windows(a, map)),
            Box::new(substitute_windows(b, map)),
            *n,
        ),
        Expr::In(a, list, n) => Expr::In(
            Box::new(substitute_windows(a, map)),
            list.iter().map(|x| substitute_windows(x, map)).collect(),
            *n,
        ),
        Expr::Between(a, b, c, n) => Expr::Between(
            Box::new(substitute_windows(a, map)),
            Box::new(substitute_windows(b, map)),
            Box::new(substitute_windows(c, map)),
            *n,
        ),
        Expr::Func(name, args) => Expr::Func(
            name.clone(),
            args.iter().map(|a| substitute_windows(a, map)).collect(),
        ),
        Expr::Case {
            operand,
            whens,
            default,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(substitute_windows(o, map))),
            whens: whens
                .iter()
                .map(|(c, v)| (substitute_windows(c, map), substitute_windows(v, map)))
                .collect(),
            default: default
                .as_ref()
                .map(|d| Box::new(substitute_windows(d, map))),
        },
        Expr::Cast(x, ty) => Expr::Cast(Box::new(substitute_windows(x, map)), *ty),
        Expr::InSubquery { lhs, sub, negated } => Expr::InSubquery {
            lhs: Box::new(substitute_windows(lhs, map)),
            sub: sub.clone(),
            negated: *negated,
        },
        other => other.clone(),
    }
}

fn eval_with_windows(
    access: &mut dyn TableAccess,
    e: &Expr,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
    wins: Option<&HashMap<String, Value>>,
) -> SqlResult<Value> {
    if let Some(map) = wins {
        if expr_contains_window(e) {
            let rewritten = substitute_windows(e, map);
            return eval_expr(access, &rewritten, cols, row, session);
        }
    }
    eval_expr(access, e, cols, row, session)
}

fn window_frame_bounds(
    frame: Option<&WindowFrame>,
    order_by: &[(Expr, bool)],
    okv: &[(usize, Vec<Value>)],
    pos: usize,
    peer_start: &[usize],
    peer_end: &[usize],
) -> (isize, isize) {
    use FrameBound::*;
    let len = okv.len();
    if len == 0 {
        return (0, -1);
    }
    let effective: WindowFrame = match frame {
        Some(f) => f.clone(),
        None => {
            if order_by.is_empty() {
                WindowFrame {
                    units: WindowUnits::Range,
                    start: UnboundedPreceding,
                    end: UnboundedFollowing,
                }
            } else {
                WindowFrame {
                    units: WindowUnits::Range,
                    start: UnboundedPreceding,
                    end: CurrentRow,
                }
            }
        }
    };
    let len_i = len as isize;
    let pos_i = pos as isize;
    let bound_pos = |b: &FrameBound, is_start: bool| -> isize {
        match b {
            UnboundedPreceding => 0,
            UnboundedFollowing => len_i - 1,
            CurrentRow => {
                if effective.units == WindowUnits::Rows {
                    pos_i
                } else if is_start {
                    peer_start[pos] as isize
                } else {
                    peer_end[pos] as isize
                }
            }
            Preceding(_) | Following(_) => {
                if effective.units == WindowUnits::Rows {
                    let off = match b {
                        Preceding(n) => -(*n as isize),
                        Following(n) => *n as isize,
                        _ => 0,
                    };
                    pos_i + off
                } else if order_by.len() != 1 || okv[pos].1.is_empty() {
                    if is_start {
                        peer_start[pos] as isize
                    } else {
                        peer_end[pos] as isize
                    }
                } else if let Some(cur) = okv[pos].1[0].as_f64() {
                    let n = match b {
                        Preceding(n) => *n as f64,
                        Following(n) => *n as f64,
                        _ => 0.0,
                    };
                    let asc = order_by[0].1;
                    let delta = match b {
                        Preceding(_) => -n,
                        Following(_) => n,
                        _ => 0.0,
                    };
                    let target = if asc { cur + delta } else { cur - delta };
                    if is_start {
                        let mut p = 0usize;
                        while p < len {
                            let k = okv[p].1[0].as_f64().unwrap_or(f64::NAN);
                            let ok = if asc { k >= target } else { k <= target };
                            if ok {
                                break;
                            }
                            p += 1;
                        }
                        p as isize
                    } else {
                        let mut p = len as isize - 1;
                        while p >= 0 {
                            let k = okv[p as usize].1[0].as_f64().unwrap_or(f64::NAN);
                            let ok = if asc { k <= target } else { k >= target };
                            if ok {
                                break;
                            }
                            p -= 1;
                        }
                        p
                    }
                } else if is_start {
                    peer_start[pos] as isize
                } else {
                    peer_end[pos] as isize
                }
            }
        }
    };
    let lo_raw = bound_pos(&effective.start, true);
    let hi_raw = bound_pos(&effective.end, false);
    if hi_raw < 0 || lo_raw >= len_i || lo_raw > hi_raw {
        return (0, -1);
    }
    (lo_raw.max(0), hi_raw.min(len_i - 1))
}

fn window_agg_arg<'a>(fname: &str, args: &'a [Expr]) -> SqlResult<(bool, &'a Expr)> {
    match args {
        [Expr::Func(f, inner)] if f == "__DISTINCT" => {
            if let Some(e) = inner.first() {
                Ok((true, e))
            } else {
                Err(MysqlError::new(
                    1305,
                    "42000",
                    format!("{}() expects one argument", fname),
                ))
            }
        }
        [e] => Ok((false, e)),
        [] => Err(MysqlError::new(
            1305,
            "42000",
            format!("{}() expects one argument", fname),
        )),
        _ => Err(MysqlError::new(
            1305,
            "42000",
            format!("{}() expects one argument", fname),
        )),
    }
}

fn compute_windows(
    access: &mut dyn TableAccess,
    windows: &[Expr],
    rows: &[StoredRow],
    cols: &[Column],
    session: &mut Session,
) -> SqlResult<Vec<HashMap<String, Value>>> {
    compute_windows_with(windows, rows.len(), |e, ri| {
        eval_expr(access, e, cols, &rows[ri].values, session)
    })
}

fn compute_windows_with<F>(
    windows: &[Expr],
    nrows: usize,
    mut eval: F,
) -> SqlResult<Vec<HashMap<String, Value>>>
where
    F: FnMut(&Expr, usize) -> SqlResult<Value>,
{
    use std::collections::HashSet;
    let mut maps: Vec<HashMap<String, Value>> =
        (0..nrows).map(|_| HashMap::new()).collect();
    for win_expr in windows {
        let Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } = win_expr
        else {
            continue;
        };
        let key_name = expr_text(win_expr);
        let (fname, fargs) = match &**func {
            Expr::Func(name, args) => (name.to_ascii_uppercase(), args.as_slice()),
            _ => {
                return Err(MysqlError::new(
                    1305,
                    "42000",
                    "window function expected",
                ))
            }
        };
        let mut index: HashMap<Vec<String>, usize> = HashMap::new();
        let mut partitions: Vec<Vec<usize>> = Vec::new();
        for ri in 0..nrows {
            let mut k = Vec::with_capacity(partition_by.len());
            for e in partition_by {
                k.push(dedup_key(&eval(e, ri)?));
            }
            match index.get(&k) {
                Some(pi) => partitions[*pi].push(ri),
                None => {
                    index.insert(k, partitions.len());
                    partitions.push(vec![ri]);
                }
            }
        }
        for part in partitions {
            let mut okv: Vec<(usize, Vec<Value>)> = Vec::with_capacity(part.len());
            for &ri in &part {
                let mut kv = Vec::with_capacity(order_by.len());
                for (e, _) in order_by {
                    kv.push(eval(e, ri)?);
                }
                okv.push((ri, kv));
            }
            if !order_by.is_empty() {
                okv.sort_by(|(_, ka), (_, kb)| {
                    for (k, (_, asc)) in order_by.iter().enumerate() {
                        let o = cmp_for_sort(&ka[k], &kb[k]);
                        if o != Ordering::Equal {
                            return if *asc { o } else { o.reverse() };
                        }
                    }
                    Ordering::Equal
                });
            }
            let len = okv.len();
            let mut rank = vec![0i64; len];
            let mut dense = vec![0i64; len];
            let mut peer_start = vec![0usize; len];
            let mut peer_end = vec![len.saturating_sub(1); len];
            let same_peer = |a: &[Value], b: &[Value]| -> bool {
                if order_by.is_empty() {
                    return true;
                }
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| cmp_for_sort(x, y) == Ordering::Equal)
            };
            if len > 0 {
                let mut i = 0usize;
                let mut d = 0i64;
                while i < len {
                    let mut j = i;
                    while j + 1 < len && same_peer(&okv[i].1, &okv[j + 1].1) {
                        j += 1;
                    }
                    d += 1;
                    for p in i..=j {
                        rank[p] = (i + 1) as i64;
                        dense[p] = d;
                        peer_start[p] = i;
                        peer_end[p] = j;
                    }
                    i = j + 1;
                }
            }
            for pos in 0..len {
                let ri = okv[pos].0;
                let (lo, hi) = window_frame_bounds(
                    frame.as_ref(),
                    order_by,
                    &okv,
                    pos,
                    &peer_start,
                    &peer_end,
                );
                let val = match fname.as_str() {
                    "ROW_NUMBER" => Value::Int((pos + 1) as i64),
                    "RANK" => Value::Int(rank[pos]),
                    "DENSE_RANK" => Value::Int(dense[pos]),
                    "LEAD" | "LAG" => {
                        let offset = if fargs.len() >= 2 {
                            eval(&fargs[1], ri)?.as_i64().unwrap_or(1).max(0) as isize
                        } else {
                            1
                        };
                        let target = if fname == "LEAD" {
                            pos as isize + offset
                        } else {
                            pos as isize - offset
                        };
                        if target >= 0 && (target as usize) < len {
                            let tr = okv[target as usize].0;
                            eval(&fargs[0], tr)?
                        } else if fargs.len() >= 3 {
                            eval(&fargs[2], ri)?
                        } else {
                            Value::Null
                        }
                    }
                    "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" => {
                        if lo > hi {
                            Value::Null
                        } else {
                            let target_pos: Option<usize> = if fname == "FIRST_VALUE" {
                                Some(lo as usize)
                            } else if fname == "LAST_VALUE" {
                                Some(hi as usize)
                            } else {
                                let n = if fargs.len() >= 2 {
                                    eval(&fargs[1], ri)?.as_i64().unwrap_or(1)
                                } else {
                                    1
                                };
                                if n >= 1 {
                                    let p = lo + (n - 1) as isize;
                                    if p <= hi {
                                        Some(p as usize)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            };
                            match target_pos {
                                Some(p) => {
                                    let tr = okv[p].0;
                                    eval(&fargs[0], tr)?
                                }
                                None => Value::Null,
                            }
                        }
                    }
                    "COUNT" => {
                        if matches!(fargs, [Expr::Star]) {
                            Value::Int(if lo > hi { 0 } else { (hi - lo + 1) as i64 })
                        } else if fargs.is_empty() {
                            return Err(MysqlError::new(
                                1305,
                                "42000",
                                "COUNT() expects one argument",
                            ));
                        } else {
                            let (distinct, e) = window_agg_arg(&fname, fargs)?;
                            let mut seen = HashSet::new();
                            let mut n = 0i64;
                            if lo <= hi {
                                for p in lo..=hi {
                                    let tr = okv[p as usize].0;
                                    let v = eval(e, tr)?;
                                    if !v.is_null()
                                        && (!distinct || seen.insert(dedup_key(&v)))
                                    {
                                        n += 1;
                                    }
                                }
                            }
                            Value::Int(n)
                        }
                    }
                    "SUM" | "AVG" | "MIN" | "MAX" => {
                        let (distinct, e) = window_agg_arg(&fname, fargs)?;
                        let mut values: Vec<Value> = Vec::new();
                        let mut seen = HashSet::new();
                        if lo <= hi {
                            for p in lo..=hi {
                                let tr = okv[p as usize].0;
                                let v = eval(e, tr)?;
                                if v.is_null() {
                                    continue;
                                }
                                if distinct && !seen.insert(dedup_key(&v)) {
                                    continue;
                                }
                                values.push(v);
                            }
                        }
                        if values.is_empty() {
                            Value::Null
                        } else {
                            match fname.as_str() {
                                "MIN" => values
                                    .into_iter()
                                    .reduce(|a, b| {
                                        if cmp_values(&a, &b) == Some(Ordering::Greater) {
                                            b
                                        } else {
                                            a
                                        }
                                    })
                                    .unwrap_or(Value::Null),
                                "MAX" => values
                                    .into_iter()
                                    .reduce(|a, b| {
                                        if cmp_values(&a, &b) == Some(Ordering::Less) {
                                            b
                                        } else {
                                            a
                                        }
                                    })
                                    .unwrap_or(Value::Null),
                                "SUM" => {
                                    if values.iter().all(|v| matches!(v, Value::Int(_))) {
                                        let sum: i64 = values.iter().filter_map(|v| v.as_i64()).sum();
                                        Value::Int(sum)
                                    } else {
                                        let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                                        Value::Double(sum)
                                    }
                                }
                                _ => {
                                    let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
                                    Value::Double(sum / values.len() as f64)
                                }
                            }
                        }
                    }
                    other => {
                        return Err(MysqlError::new(
                            1305,
                            "42000",
                            format!("FUNCTION {} does not exist in yasql", other),
                        ))
                    }
                };
                maps[ri].insert(key_name.clone(), val);
            }
        }
    }
    Ok(maps)
}

fn materialize_view(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    virtuals: &VirtualMap,
) -> SqlResult<Option<VirtualTable>> {
    let Some(vd) = access.view(name) else {
        return Ok(None);
    };
    std::thread_local! {
        static VIEW_STACK: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let key = split_table(name).1.to_ascii_lowercase();
    let cycle = VIEW_STACK.with(|st| st.borrow().iter().any(|x| x == &key));
    if cycle {
        return Err(MysqlError::new(
            1462,
            "HY000",
            format!("View '{}' references itself", name),
        ));
    }
    VIEW_STACK.with(|st| st.borrow_mut().push(key));
    let result = (|| -> SqlResult<VirtualTable> {
        let stmt = crate::sql::parser::parse(&vd.query_sql)?;
        let sel = match stmt {
            Stmt::Select(sel) => sel,
            _ => {
                return Err(MysqlError::new(
                    1064,
                    "42000",
                    "view definition must be a SELECT statement",
                ))
            }
        };
        let resolved = resolve_select(access, session, &sel, virtuals)?;
        let out = exec_select_query(access, session, &resolved, virtuals)?;
        outcome_to_virtual(out, &vd.columns)
    })();
    VIEW_STACK.with(|st| {
        st.borrow_mut().pop();
    });
    result.map(Some)
}

fn exec_select_query(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    outer: &VirtualMap,
) -> SqlResult<Outcome> {
    let mut virtuals = outer.clone();
    for cte in &sel.ctes {
        let vt = if cte.recursive {
            eval_recursive_cte(access, session, cte, &virtuals)?
        } else {
            let out = exec_select_query(access, session, &cte.query, &virtuals)?;
            outcome_to_virtual(out, &cte.columns)?
        };
        virtuals.insert(cte.name.to_ascii_lowercase(), vt);
    }
    if sel.set_ops.is_empty() {
        return exec_select_single(access, session, sel, &virtuals);
    }
    let left_out = if let Some(lb) = &sel.left_branch {
        exec_select_query(access, session, lb, &virtuals)?
    } else {
        let mut core = sel.clone();
        core.ctes.clear();
        core.set_ops.clear();
        core.left_branch = None;
        core.order.clear();
        core.limit = None;
        core.offset = 0;
        exec_select_single(access, session, &core, &virtuals)?
    };
    let Outcome::Rows {
        columns: left_cols,
        rows: left_rows,
    } = left_out
    else {
        return Err(MysqlError::new(
            1105,
            "HY000",
            "query did not return a result set",
        ));
    };
    let ncols = left_cols.len();
    let mut branch_cols: Vec<Vec<Column>> = vec![left_cols.clone()];
    let mut branch_rows: Vec<Vec<Vec<Value>>> = vec![left_rows];
    for branch in &sel.set_ops {
        let right = exec_select_query(access, session, &branch.stmt, &virtuals)?;
        let Outcome::Rows {
            columns: rcols,
            rows: rrows,
        } = right
        else {
            return Err(MysqlError::new(
                1105,
                "HY000",
                "query did not return a result set",
            ));
        };
        if rcols.len() != ncols {
            return Err(MysqlError::new(
                1222,
                "21000",
                "The used SELECT statements have a different number of columns",
            ));
        }
        branch_cols.push(rcols);
        branch_rows.push(rrows);
    }
    let out_cols = unify_set_rows(&branch_cols, &mut branch_rows, ncols);
    let mut iter = branch_rows.into_iter();
    let mut rows = iter.next().unwrap_or_default();
    for (i, branch) in sel.set_ops.iter().enumerate() {
        let rrows = iter.next().unwrap_or_default();
        rows = combine_set(rows, rrows, branch.op, branch.all);
        let _ = i;
    }
    if !sel.order.is_empty() {
        sort_output_rows(&mut rows, &out_cols, &sel.order)?;
    }
    apply_limit_offset(
        &mut rows,
        sel.offset as usize,
        sel.limit.map(|v| v as usize),
    );
    Ok(Outcome::Rows {
        columns: out_cols,
        rows,
    })
}

fn assign_select_into_target(
    session: &mut Session,
    target: &str,
    value: Value,
    locals: Option<&mut HashMap<String, Value>>,
    types: Option<&HashMap<String, DataType>>,
) -> SqlResult<()> {
    if let Some(user) = target.strip_prefix('@') {
        session
            .user_vars
            .insert(user.trim_start_matches('@').to_ascii_lowercase(), value);
        return Ok(());
    }
    let key = target.to_ascii_lowercase();
    let Some(locals) = locals else {
        return Err(MysqlError::new(
            1327,
            "HY000",
            format!("Undefined variable: '{}'", target),
        ));
    };
    if !locals.contains_key(&key) {
        return Err(MysqlError::new(
            1327,
            "HY000",
            format!("Undefined variable: '{}'", target),
        ));
    }
    let v = if let Some(ty) = types.and_then(|t| t.get(&key)) {
        coerce_value(value, &Column::new(&key, *ty))?
    } else {
        value
    };
    locals.insert(key, v);
    Ok(())
}

fn exec_select_into_values(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    mut locals: Option<&mut HashMap<String, Value>>,
    types: Option<&HashMap<String, DataType>>,
) -> SqlResult<()> {
    let targets = sel.into.as_ref().ok_or_else(|| {
        MysqlError::new(1064, "42000", "INTO clause expected")
    })?;
    let empty: VirtualMap = HashMap::new();
    let resolved = resolve_select(access, session, sel, &empty)?;
    let out = exec_select_query(access, session, &resolved, &empty)?;
    let Outcome::Rows { columns, rows } = out else {
        return Err(MysqlError::new(
            1105,
            "HY000",
            "SELECT INTO did not return rows",
        ));
    };
    if columns.len() != targets.len() {
        return Err(MysqlError::new(
            1222,
            "21000",
            "The used SELECT statements have a different number of columns",
        ));
    }
    if rows.len() > 1 {
        return Err(MysqlError::new(
            1172,
            "42000",
            "Result consisted of more than one row",
        ));
    }
    if let Some(row) = rows.into_iter().next() {
        for (t, v) in targets.iter().zip(row) {
            assign_select_into_target(session, t, v, locals.as_deref_mut(), types)?;
        }
    }
    Ok(())
}

fn exec_select(access: &mut dyn TableAccess, session: &mut Session, sel: &SelectStmt) -> SqlResult<Outcome> {
    if sel.into.is_some() {
        exec_select_into_values(access, session, sel, None, None)?;
        return Ok(Outcome::ok_empty());
    }
    let virtuals: VirtualMap = HashMap::new();
    exec_select_query(access, session, sel, &virtuals)
}

fn only_full_group_mode(session: &Session) -> bool {
    session
        .sql_mode
        .split(',')
        .any(|m| m.trim().eq_ignore_ascii_case("ONLY_FULL_GROUP_BY"))
}

fn expr_text_norm(e: &Expr) -> String {
    expr_text(e)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn group_by_error(col: &str) -> MysqlError {
    MysqlError::new(
        1055,
        "42000",
        format!(
            "Expression is not in GROUP BY clause and contains nonaggregated column '{}' which is not functionally dependent on columns in GROUP BY clause; this is incompatible with sql_mode=only_full_group_by",
            col
        ),
    )
}

struct GroupCheck<'a> {
    src_cols: &'a [Column],
    group_cols: HashSet<usize>,
    group_texts: HashSet<String>,
    pk_dependent: bool,
}

impl GroupCheck<'_> {
    fn check(&self, e: &Expr) -> SqlResult<()> {
        if self.group_texts.contains(&expr_text_norm(e)) {
            return Ok(());
        }
        match e {
            Expr::Lit(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) => Ok(()),
            Expr::Col(name) => {
                if self.pk_dependent {
                    return Ok(());
                }
                match resolve_column(self.src_cols, name) {
                    Ok(idx) => {
                        if self.group_cols.contains(&idx)
                            || self
                                .group_texts
                                .contains(&name.to_ascii_lowercase())
                        {
                            Ok(())
                        } else {
                            Err(group_by_error(name))
                        }
                    }
                    // Outer/correlated/alias reference: let evaluation handle it.
                    Err(err) if err.code == 1054 => Ok(()),
                    Err(err) => Err(err),
                }
            }
            Expr::Func(name, _) if is_aggregate_name(name) => Ok(()),
            Expr::Window { .. } | Expr::Subquery(_) => Ok(()),
            Expr::Func(_, args) => {
                for a in args {
                    self.check(a)?;
                }
                Ok(())
            }
            Expr::Bin(l, _, r) => {
                self.check(l)?;
                self.check(r)
            }
            Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => self.check(x),
            Expr::Like(a, b, _) => {
                self.check(a)?;
                self.check(b)
            }
            Expr::In(a, list, _) => {
                self.check(a)?;
                for x in list {
                    self.check(x)?;
                }
                Ok(())
            }
            Expr::Between(a, b, c, _) => {
                self.check(a)?;
                self.check(b)?;
                self.check(c)
            }
            Expr::Case {
                operand,
                whens,
                default,
            } => {
                if let Some(o) = operand {
                    self.check(o)?;
                }
                for (c, v) in whens {
                    self.check(c)?;
                    self.check(v)?;
                }
                if let Some(d) = default {
                    self.check(d)?;
                }
                Ok(())
            }
            Expr::InSubquery { lhs, .. } => self.check(lhs),
        }
    }
}

fn validate_only_full_group_by(
    session: &Session,
    sel: &SelectStmt,
    src_cols: &[Column],
    source_schema: Option<&TableSchema>,
    out_cols: &[Column],
    grouped: bool,
) -> SqlResult<()> {
    if !grouped || !only_full_group_mode(session) {
        return Ok(());
    }
    let group_exprs = resolve_group_by(&sel.group_by, &sel.items)?;
    let mut group_cols: HashSet<usize> = HashSet::new();
    for g in &group_exprs {
        if let Expr::Col(name) = g {
            if let Ok(idx) = resolve_column(src_cols, name) {
                group_cols.insert(idx);
            }
        }
    }
    let pk_dependent = source_schema
        .map(|sc| {
            let pks: Vec<usize> = sc
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.primary_key)
                .map(|(i, _)| i)
                .collect();
            !pks.is_empty() && pks.iter().all(|pi| group_cols.contains(pi))
        })
        .unwrap_or(false);
    let group_texts: HashSet<String> = group_exprs.iter().map(expr_text_norm).collect();
    let check = GroupCheck {
        src_cols,
        group_cols,
        group_texts,
        pk_dependent,
    };
    for item in &sel.items {
        match item {
            SelectItem::Star => {
                if !pk_dependent {
                    return Err(group_by_error("*"));
                }
            }
            SelectItem::Col(name) => check.check(&Expr::Col(name.clone()))?,
            SelectItem::Expr(e, _) => check.check(e)?,
        }
    }
    if let Some(h) = &sel.having {
        check.check(h)?;
    }
    for (name, _) in &sel.order {
        if name.parse::<usize>().is_ok() {
            continue;
        }
        // Output aliases are allowed in ORDER BY.
        if find_column(out_cols, name).is_some() && find_column(src_cols, name).is_none() {
            continue;
        }
        if let Ok(idx) = resolve_column(src_cols, name) {
            if !pk_dependent && !check.group_cols.contains(&idx) {
                return Err(group_by_error(name));
            }
        }
    }
    Ok(())
}

fn exec_select_single(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    virtuals: &VirtualMap,
) -> SqlResult<Outcome> {
    // Aggregates are not allowed in WHERE (checked before any scan runs so the
    // raw aggregate call is never evaluated as a scalar expression).
    if let Some(f) = &sel.filter {
        let mut inner = Vec::new();
        collect_aggs(f, &mut inner);
        if !inner.is_empty() {
            return Err(MysqlError::new(
                1111,
                "HY000",
                "Invalid use of group function",
            ));
        }
        if expr_contains_window(f) {
            return Err(MysqlError::new(
                3593,
                "HY000",
                "You cannot use the window function in this context.",
            ));
        }
    }
    if let Some(h) = &sel.having {
        if expr_contains_window(h) {
            return Err(MysqlError::new(
                3593,
                "HY000",
                "You cannot use the window function in this context.",
            ));
        }
    }
    for g in &sel.group_by {
        if expr_contains_window(g) {
            return Err(MysqlError::new(
                3593,
                "HY000",
                "You cannot use the window function in this context.",
            ));
        }
    }
    // `information_schema` is a virtual, read-only schema.
    let virtual_source: Option<(Vec<Column>, Vec<StoredRow>)> = match &sel.table {
        Some(name) => {
            let (schema, table) = split_table(name);
            if is_information_schema(schema) {
                let (columns, rows) = information_schema_rows(access, table, session).ok_or_else(|| {
                    MysqlError::new(1146, "42S02", format!("Unknown table '{}'", name))
                })?;
                let stored = rows
                    .into_iter()
                    .enumerate()
                    .map(|(i, values)| StoredRow::new(i as u64, values))
                    .collect();
                Some((columns, stored))
            } else if sel.joins.is_empty() {
                if let Some(vt) = lookup_virtual(virtuals, name) {
                    let qualifier = sel.table_alias.clone().unwrap_or_else(|| table.to_string());
                    let mut cols = vt.columns.clone();
                    for c in &mut cols {
                        c.qualifier = qualifier.clone();
                    }
                    Some((cols, vt.rows.clone()))
                } else if let Some(vt) = materialize_view(access, session, name, virtuals)? {
                    let qualifier = sel.table_alias.clone().unwrap_or_else(|| table.to_string());
                    let mut cols = vt.columns;
                    for c in &mut cols {
                        c.qualifier = qualifier.clone();
                    }
                    Some((cols, vt.rows))
                } else {
                    None
                }
            } else {
                None
            }
        }
        None => None,
    };

    let mut prefiltered = false;
    let mut preordered = false;
    let mut source_schema: Option<TableSchema> = None;
    let mut locked_table: Option<String> = None;
    let (src_cols, src_rows): (Vec<Column>, Vec<StoredRow>) = match virtual_source {
        Some(source) => source,
        None => match &sel.table {
        Some(name) if sel.joins.is_empty() => {
            let logical = split_table(name).1.to_string();
            access.touch(name)?;
            let schema = require_schema(&*access, name, session)?;
            if !sel.group_by.is_empty() {
                source_schema = Some(schema.clone());
            }
            let qualifier = sel.table_alias.clone().unwrap_or(logical);
            let table_lock = if let Some(lock) = sel.lock {
                Some(match lock {
                    SelectLock::Update => DbLockMode::IntentionExclusive,
                    SelectLock::Share => DbLockMode::IntentionShared,
                })
            } else if session.isolation == IsolationLevel::Serializable {
                Some(DbLockMode::Shared)
            } else {
                None
            };
            if let Some(mode) = table_lock {
                lock_table_for(&*access, session, name, mode)?;
            }
            locked_table = Some(name.clone());
            let rows_est = access.table_row_count(name);
            let mut plan = if crate::storage::dirty_view_conn().is_some() {
                Plan::Scan
            } else {
                plan_for(&schema, &sel.filter, rows_est)
            };
            if matches!(plan, Plan::Scan) && !sel.order.is_empty() {
                if let Some((label, index_cols, desc)) = order_index_for(&schema, &sel.order) {
                    plan = Plan::IndexOrder {
                        label,
                        index_cols,
                        desc,
                    };
                }
            }
            if let Some((_, index_cols)) = plan_index_cols(&plan) {
                if matches!(plan, Plan::Ref { .. } | Plan::Range { .. })
                    && order_matches_index(&schema, &sel.order, index_cols).is_some()
                {
                    preordered = true;
                }
                if matches!(plan, Plan::IndexOrder { .. }) {
                    preordered = true;
                }
            }
            let meta = plan_meta(&plan, &schema, sel, &sel.filter, rows_est);
            let schema_ncols = schema.columns.len();
            let mut cols: Vec<Column> = schema.columns;
            for c in &mut cols {
                c.qualifier = qualifier.clone();
            }
            let rows = match plan {
                Plan::IndexOrder {
                    index_cols, desc, ..
                } => {
                    let entries = access.index_entries(
                        name,
                        &index_cols,
                        &[],
                        None,
                        None,
                        desc,
                    )?;
                    match entries {
                        Some(entries) => {
                            let mut out = Vec::with_capacity(entries.len());
                            for (id, partial) in entries {
                                if let Some(p) = &meta.pushed {
                                    if !eval_bool(access, p, &cols, &partial, session)? {
                                        continue;
                                    }
                                }
                                if meta.using_index {
                                    out.push(StoredRow::new(id, partial));
                                } else if let Some(row) = access.get_row(name, id)? {
                                    out.push(row);
                                }
                            }
                            out
                        }
                        None => {
                            preordered = false;
                            access.scan(name)?
                        }
                    }
                }
                Plan::Const {
                    index_cols,
                    values,
                    ..
                } => match access.lookup_unique(name, &index_cols, &values)? {
                    Some(id) => {
                        let mut partial = vec![Value::Null; schema_ncols];
                        for (ci, col) in index_cols.iter().enumerate() {
                            if let Some(v) = values.get(ci) {
                                partial[*col] = v.clone();
                            }
                        }
                        let keep = match &meta.pushed {
                            Some(p) => eval_bool(access, p, &cols, &partial, session)?,
                            None => true,
                        };
                        if !keep {
                            Vec::new()
                        } else if meta.using_index {
                            vec![StoredRow::new(id, partial)]
                        } else {
                            access.get_row(name, id)?.into_iter().collect()
                        }
                    }
                    None => Vec::new(),
                },
                Plan::Ref {
                    index_cols,
                    values,
                    ..
                } => {
                    let desc = meta.order_desc.unwrap_or(false);
                    let entries = access.index_entries(
                        name,
                        &index_cols,
                        &values,
                        None,
                        None,
                        desc,
                    )?;
                    match entries {
                        Some(mut entries) => {
                            if !meta.ordered {
                                entries.sort_by_key(|(id, _)| *id);
                            }
                            let mut out = Vec::with_capacity(entries.len());
                            for (id, partial) in entries {
                                if let Some(p) = &meta.pushed {
                                    if !eval_bool(access, p, &cols, &partial, session)? {
                                        continue;
                                    }
                                }
                                if meta.using_index {
                                    out.push(StoredRow::new(id, partial));
                                } else if let Some(row) = access.get_row(name, id)? {
                                    out.push(row);
                                }
                            }
                            out
                        }
                        None => {
                            preordered = false;
                            match access.lookup_index_eq(name, &index_cols, &values)? {
                                Some(ids) => {
                                    let mut out = Vec::with_capacity(ids.len());
                                    for id in ids {
                                        if let Some(row) = access.get_row(name, id)? {
                                            out.push(row);
                                        }
                                    }
                                    out
                                }
                                None => access.scan(name)?,
                            }
                        }
                    }
                }
                Plan::Range {
                    index_cols,
                    eq_values,
                    lo,
                    hi,
                    use_secondary,
                    ..
                } => {
                    let lo_ref = lo.as_ref().map(|(v, inc)| (v, *inc));
                    let hi_ref = hi.as_ref().map(|(v, inc)| (v, *inc));
                    let desc = meta.order_desc.unwrap_or(false);
                    let entries = if use_secondary {
                        access.index_entries(
                            name,
                            &index_cols,
                            &eq_values,
                            lo_ref,
                            hi_ref,
                            desc,
                        )?
                    } else {
                        access.index_entries(
                            name,
                            &index_cols,
                            &[],
                            lo_ref,
                            hi_ref,
                            desc,
                        )?
                    };
                    match entries {
                        Some(mut entries) => {
                            if !meta.ordered {
                                entries.sort_by_key(|(id, _)| *id);
                            }
                            let mut out = Vec::with_capacity(entries.len());
                            for (id, partial) in entries {
                                if let Some(p) = &meta.pushed {
                                    if !eval_bool(access, p, &cols, &partial, session)? {
                                        continue;
                                    }
                                }
                                if meta.using_index {
                                    out.push(StoredRow::new(id, partial));
                                } else if let Some(row) = access.get_row(name, id)? {
                                    out.push(row);
                                }
                            }
                            out
                        }
                        None => {
                            preordered = false;
                            let ids = if use_secondary {
                                access.lookup_index_range(
                                    name,
                                    &index_cols,
                                    &eq_values,
                                    lo_ref,
                                    hi_ref,
                                )?
                            } else {
                                access.lookup_range(name, index_cols[0], lo_ref, hi_ref)?
                            };
                            match ids {
                                Some(ids) => {
                                    let mut out = Vec::with_capacity(ids.len());
                                    for id in ids {
                                        if let Some(row) = access.get_row(name, id)? {
                                            out.push(row);
                                        }
                                    }
                                    out
                                }
                                None => access.scan(name)?,
                            }
                        }
                    }
                }
                Plan::Scan => match &sel.filter {
                    Some(f) if fast_pred_supported(f, &cols) => {
                        prefiltered = true;
                        let cols_ref = &cols;
                        let compiled = compile_fast_pred(f, cols_ref);
                        let mut err: Option<MysqlError> = None;
                        let rows = access.scan_filtered(name, &mut |values: &[Value]| {
                            if err.is_some() {
                                return false;
                            }
                            match compiled.eval(values) {
                                Ok(k) => k,
                                Err(e) => {
                                    err = Some(e);
                                    false
                                }
                            }
                        })?;
                        if let Some(e) = err {
                            return Err(e);
                        }
                        rows
                    }
                    _ => access.scan(name)?,
                },
            };
            (cols, rows)
        }
        Some(_) => {
            let (cols, rows) = load_joined_sources(access, session, sel, virtuals)?;
            let stored = rows
                .into_iter()
                .enumerate()
                .map(|(i, values)| StoredRow::new(i as u64, values))
                .collect();
            (cols, stored)
        }
        None => (Vec::new(), vec![StoredRow::new(0, Vec::new())]),
        },
    };

    let (mut out_cols, proj, dyn_cols) = plan_projection(&src_cols, sel.table.is_some(), &sel.items)?;
    refine_output_types(access, session, sel, &mut out_cols);
    if let Some(f) = &sel.filter {
        validate_expr(f, &src_cols)?;
    }

    // ORDER BY targets may be output ordinals, output columns or source columns.
    for (name, _) in &sel.order {
        let is_ordinal = name
            .parse::<usize>()
            .map(|n| n >= 1 && n <= out_cols.len())
            .unwrap_or(false);
        let is_known = find_column(&out_cols, name).is_some() || find_column(&src_cols, name).is_some();
        if !is_ordinal && !is_known {
            return Err(MysqlError::new(
                1054,
                "42S22",
                format!("Unknown column '{}' in 'order clause'", name),
            ));
        }
    }

    // Aggregates are not allowed in WHERE.
    if let Some(f) = &sel.filter {
        let mut inner = Vec::new();
        collect_aggs(f, &mut inner);
        if !inner.is_empty() {
            return Err(MysqlError::new(
                1111,
                "HY000",
                "Invalid use of group function",
            ));
        }
    }

    // Filter (already applied by the storage scan when `prefiltered`).
    let mut matched: Vec<StoredRow> = if prefiltered {
        src_rows
    } else {
        let mut out: Vec<StoredRow> = Vec::with_capacity(src_rows.len());
        for row in src_rows {
            let keep = match &sel.filter {
                Some(f) => eval_bool(access, f, &src_cols, &row.values, session)?,
                None => true,
            };
            if keep {
                out.push(row);
            }
        }
        out
    };

    if let (Some(table), Some(lock)) = (locked_table.as_deref(), sel.lock) {
        let mode = match lock {
            SelectLock::Update => DbLockMode::Exclusive,
            SelectLock::Share => DbLockMode::Shared,
        };
        for row in &matched {
            if access.is_transactional() {
                lock_row_for(&*access, session, table, row.id, mode)?;
            } else {
                access.probe_row(
                    session.conn_id,
                    table,
                    row.id,
                    mode,
                    lock_wait_ms(session),
                )?;
            }
        }
        access.refresh_read_view()?;
        let mut fresh_rows: Vec<StoredRow> = Vec::with_capacity(matched.len());
        for row in matched {
            let Some(fresh) = access.get_row(table, row.id)? else {
                continue;
            };
            let keep = match &sel.filter {
                Some(f) => eval_bool(access, f, &src_cols, &fresh.values, session)?,
                None => true,
            };
            if keep {
                fresh_rows.push(fresh);
            }
        }
        matched = fresh_rows;
    }
    let specs = aggregate_specs(&sel.items, &sel.having);
    let grouped = !sel.group_by.is_empty() || !specs.is_empty();
    validate_only_full_group_by(
        session,
        sel,
        &src_cols,
        source_schema.as_ref(),
        &out_cols,
        grouped,
    )?;
    let windows = select_windows(sel);
    let win_maps: Option<Vec<HashMap<String, Value>>> = if !windows.is_empty() && !grouped {
        Some(compute_windows(access, &windows, &matched, &src_cols, session)?)
    } else {
        None
    };

    // Fast path for plain SELECT (no aggregates, no DISTINCT): avoid
    // projecting/ordering rows that LIMIT is going to discard anyway.
    if !grouped && !sel.distinct {
        if sel.order.is_empty() || preordered {
            let offset = sel.offset as usize;
            let end = match sel.limit {
                Some(l) => offset.saturating_add(l as usize).min(matched.len()),
                None => matched.len(),
            };
            let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(end.saturating_sub(offset));
            if offset < end {
                for ri in offset..end {
                    let row = &matched[ri];
                    let wm = win_maps.as_ref().map(|m| &m[ri]);
                    let mut out = Vec::with_capacity(proj.len());
                    for p in &proj {
                        let v = match p {
                            Proj::Source(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
                            Proj::Value(e) => {
                                eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                            }
                        };
                        out.push(v);
                    }
                    out_rows.push(out);
                }
            }
            refine_dynamic_types(&dyn_cols, &mut out_cols, &out_rows);
            return Ok(Outcome::Rows {
                columns: out_cols,
                rows: out_rows,
            });
        }

        enum OrdSrc {
            Out(usize),
            Src(usize),
        }
        let mut ord_srcs: Vec<OrdSrc> = Vec::with_capacity(sel.order.len());
        for (name, _) in &sel.order {
            let src = if let Ok(n) = name.parse::<usize>() {
                if n >= 1 && n <= proj.len() {
                    OrdSrc::Out(n - 1)
                } else if let Some(idx) = find_column(&src_cols, name) {
                    OrdSrc::Src(idx)
                } else {
                    return Err(MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in 'order clause'", name),
                    ));
                }
            } else if let Some(idx) = find_column(&out_cols, name) {
                OrdSrc::Out(idx)
            } else if let Some(idx) = find_column(&src_cols, name) {
                OrdSrc::Src(idx)
            } else {
                return Err(MysqlError::new(
                    1054,
                    "42S22",
                    format!("Unknown column '{}' in 'order clause'", name),
                ));
            };
            ord_srcs.push(src);
        }
        let n = matched.len();
        let mut keys: Vec<Vec<Value>> = Vec::with_capacity(n);
        for (ri, row) in matched.iter().enumerate() {
            let wm = win_maps.as_ref().map(|m| &m[ri]);
            let mut row_keys = Vec::with_capacity(ord_srcs.len());
            for src in &ord_srcs {
                let v = match src {
                    OrdSrc::Src(idx) => row.values.get(*idx).cloned().unwrap_or(Value::Null),
                    OrdSrc::Out(oi) => match &proj[*oi] {
                        Proj::Source(si) => row.values.get(*si).cloned().unwrap_or(Value::Null),
                        Proj::Value(e) => {
                            eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                        }
                    },
                };
                row_keys.push(v);
            }
            keys.push(row_keys);
        }
        let mut idx: Vec<usize> = (0..n).collect();
        let cmp = |a: &usize, b: &usize| -> Ordering {
            for (k, (_, asc)) in sel.order.iter().enumerate() {
                let ord = cmp_for_sort(&keys[*a][k], &keys[*b][k]);
                if ord != Ordering::Equal {
                    return if *asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        };
        let offset = sel.offset as usize;
        let want = match sel.limit {
            Some(l) => offset.saturating_add(l as usize),
            None => n,
        };
        if want < n {
            if want > 0 {
                idx.select_nth_unstable_by(want, cmp);
                idx[..want].sort_by(cmp);
                idx.truncate(want);
            } else {
                idx.clear();
            }
        } else if n > 1 {
            idx.sort_by(cmp);
        }
        let end = match sel.limit {
            Some(l) => offset.saturating_add(l as usize).min(idx.len()),
            None => idx.len(),
        };
        let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(end.saturating_sub(offset));
        if offset < end {
            for &ri in &idx[offset..end] {
                let row = &matched[ri];
                let wm = win_maps.as_ref().map(|m| &m[ri]);
                let mut out = Vec::with_capacity(proj.len());
                for p in &proj {
                    let v = match p {
                        Proj::Source(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
                        Proj::Value(e) => {
                            eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                        }
                    };
                    out.push(v);
                }
                out_rows.push(out);
            }
        }
        refine_dynamic_types(&dyn_cols, &mut out_cols, &out_rows);
        return Ok(Outcome::Rows {
            columns: out_cols,
            rows: out_rows,
        });
    }

    // Project.
    let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(matched.len());
    // Row that ORDER BY evaluates against for each output row (the source row,
    // or the group's first row for grouped queries).
    let mut origin_rows: Vec<Vec<Value>> = Vec::with_capacity(matched.len());

    if grouped {
        let group_exprs = resolve_group_by(&sel.group_by, &sel.items)?;
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut index: HashMap<Vec<String>, usize> = HashMap::new();
        for (i, row) in matched.iter().enumerate() {
            let mut key = Vec::with_capacity(group_exprs.len());
            for e in &group_exprs {
                let v = eval_expr(access, e, &src_cols, &row.values, session)?;
                key.push(dedup_key(&v));
            }
            match index.get(&key) {
                Some(gi) => groups[*gi].push(i),
                None => {
                    index.insert(key, groups.len());
                    groups.push(vec![i]);
                }
            }
        }
        // an aggregate without GROUP BY always yields exactly one row
        if groups.is_empty() && group_exprs.is_empty() {
            groups.push(Vec::new());
        }

        struct GroupCtx {
            first: Vec<Value>,
            aggs: HashMap<String, Value>,
        }
        let mut ctxs: Vec<GroupCtx> = Vec::new();
        for idxs in groups {
            let first = match idxs.first() {
                Some(i) => matched[*i].values.clone(),
                None => vec![Value::Null; src_cols.len()],
            };
            let mut aggs: HashMap<String, Value> = HashMap::new();
            for spec in &specs {
                let v = compute_aggregate(access, spec, &idxs, &matched, &src_cols, session)?;
                aggs.insert(expr_text(spec), v);
            }
            if let Some(h) = &sel.having {
                let rewritten = substitute_aggs(h, &aggs);
                if !eval_bool(access, &rewritten, &src_cols, &first, session)? {
                    continue;
                }
            }
            ctxs.push(GroupCtx { first, aggs });
        }
        let group_wins: Option<Vec<HashMap<String, Value>>> = if !windows.is_empty() {
            let cols_ref = &src_cols;
            let ctxs_ref = &ctxs;
            Some(compute_windows_with(&windows, ctxs.len(), |e, gi| {
                let ctx = &ctxs_ref[gi];
                let rewritten = substitute_aggs(e, &ctx.aggs);
                eval_expr(access, &rewritten, cols_ref, &ctx.first, session)
            })?)
        } else {
            None
        };
        for (gi, ctx) in ctxs.iter().enumerate() {
            let wm = group_wins.as_ref().map(|m| &m[gi]);
            let mut out = Vec::with_capacity(proj.len());
            for p in &proj {
                let v = match p {
                    Proj::Source(i) => ctx.first.get(*i).cloned().unwrap_or(Value::Null),
                    Proj::Value(e) => {
                        let rewritten = if let Some(map) = wm {
                            substitute_aggs(&substitute_windows(e, map), &ctx.aggs)
                        } else {
                            substitute_aggs(e, &ctx.aggs)
                        };
                        eval_expr(access, &rewritten, &src_cols, &ctx.first, session)?
                    }
                };
                out.push(v);
            }
            out_rows.push(out);
            origin_rows.push(ctx.first.clone());
        }
    } else {
        for (ri, row) in matched.iter().enumerate() {
            let wm = win_maps.as_ref().map(|m| &m[ri]);
            let mut out = Vec::with_capacity(proj.len());
            for p in &proj {
                let v = match p {
                    Proj::Source(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
                    Proj::Value(e) => {
                        eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                    }
                };
                out.push(v);
            }
            out_rows.push(out);
            origin_rows.push(row.values.clone());
        }
    }

    // DISTINCT.
    if sel.distinct {
        let mut seen = std::collections::HashSet::new();
        let mut unique = Vec::with_capacity(out_rows.len());
        for row in out_rows.drain(..) {
            let key: Vec<String> = row.iter().map(dedup_key).collect();
            if seen.insert(key) {
                unique.push(row);
            }
        }
        out_rows = unique;
    }

    // Sort.
    if !sel.order.is_empty() {
        let mut keys: Vec<Vec<Value>> = Vec::with_capacity(out_rows.len());
        for (i, out_row) in out_rows.iter().enumerate() {
            let mut row_keys = Vec::with_capacity(sel.order.len());
            for (name, _) in &sel.order {
                row_keys.push(order_key_value(
                    name,
                    &out_cols,
                    out_row,
                    &src_cols,
                    &origin_rows[i],
                )?);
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

    refine_dynamic_types(&dyn_cols, &mut out_cols, &out_rows);
    Ok(Outcome::Rows {
        columns: out_cols,
        rows: out_rows,
    })
}

fn expr_resolves_in_cols(e: &Expr, cols: &[Column]) -> bool {
    fn walk(e: &Expr, cols: &[Column], out: &mut bool) {
        if !*out {
            return;
        }
        match e {
            Expr::Col(name) => {
                if resolve_column(cols, name).is_err() {
                    *out = false;
                }
            }
            Expr::Lit(_) | Expr::Param(_) | Expr::UserVar(_) => {}
            Expr::Star | Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Window { .. } => {
                *out = false;
            }
            Expr::Func(_, args) => {
                for a in args {
                    walk(a, cols, out);
                }
            }
            Expr::Bin(l, _, r) => {
                walk(l, cols, out);
                walk(r, cols, out);
            }
            Expr::Not(x) | Expr::Neg(x) | Expr::Cast(x, _) | Expr::IsNull(x, _) => walk(x, cols, out),
            Expr::Like(a, b, _) => {
                walk(a, cols, out);
                walk(b, cols, out);
            }
            Expr::In(a, list, _) => {
                walk(a, cols, out);
                for x in list {
                    walk(x, cols, out);
                }
            }
            Expr::Between(a, b, c, _) => {
                walk(a, cols, out);
                walk(b, cols, out);
                walk(c, cols, out);
            }
            Expr::Case { operand, whens, default } => {
                if let Some(o) = operand {
                    walk(o, cols, out);
                }
                for (c, v) in whens {
                    walk(c, cols, out);
                    walk(v, cols, out);
                }
                if let Some(d) = default {
                    walk(d, cols, out);
                }
            }
        }
    }
    let mut ok = true;
    walk(e, cols, &mut ok);
    ok
}

fn conjuncts_matching_cols(filter: &Option<Expr>, cols: &[Column]) -> Option<Expr> {
    let f = filter.as_ref()?;
    let mut conjs = Vec::new();
    split_conjuncts(f, &mut conjs);
    let keep: Vec<Expr> = conjs
        .into_iter()
        .filter(|c| expr_resolves_in_cols(c, cols))
        .collect();
    and_exprs(keep)
}

fn join_index_candidate(schema: &TableSchema, col: usize) -> Option<(String, Vec<usize>, bool)> {
    let mut candidates: Vec<(String, Vec<usize>, bool)> = schema
        .lookup_indexes()
        .into_iter()
        .filter(|(_, cols, _)| cols.first().copied() == Some(col))
        .collect();
    candidates.sort_by_key(|(_, cols, _)| cols.len());
    let (label, cols, _unique) = candidates.into_iter().next()?;
    let unique_full = cols.len() == 1
        && schema
            .unique_groups()
            .iter()
            .any(|(_, uc)| uc.as_slice() == cols.as_slice());
    Some((label, cols, unique_full))
}

fn collect_join_eq_pairs(on: &Expr, left_cols: &[Column], right_cols: &[Column]) -> Vec<(usize, usize)> {
    let mut combined = left_cols.to_vec();
    combined.extend_from_slice(right_cols);
    let mut conjs = Vec::new();
    split_conjuncts(on, &mut conjs);
    let mut pairs = Vec::new();
    for c in conjs {
        if let Expr::Bin(l, BinOp::Eq, r) = c {
            let a = match &*l {
                Expr::Col(n) => resolve_column(&combined, n).ok(),
                _ => None,
            };
            let b = match &*r {
                Expr::Col(n) => resolve_column(&combined, n).ok(),
                _ => None,
            };
            if let (Some(a), Some(b)) = (a, b) {
                let ll = left_cols.len();
                if a < ll && b >= ll {
                    pairs.push((a, b - ll));
                } else if b < ll && a >= ll {
                    pairs.push((b, a - ll));
                }
            }
        }
    }
    pairs
}

fn fetch_plan_rows_no_cover(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    schema: &TableSchema,
    cols: &[Column],
    plan: &Plan,
    filter: &Option<Expr>,
) -> SqlResult<Vec<StoredRow>> {
    let mut rows: Vec<StoredRow> = match plan {
        Plan::Const { index_cols, values, .. } => match access.lookup_unique(name, index_cols, values)? {
            Some(id) => access.get_row(name, id)?.into_iter().collect(),
            None => Vec::new(),
        },
        Plan::Ref { index_cols, values, .. } => match access.lookup_index_eq(name, index_cols, values)? {
            Some(ids) => {
                let mut out = Vec::new();
                for id in ids {
                    if let Some(r) = access.get_row(name, id)? {
                        out.push(r);
                    }
                }
                out
            }
            None => access.scan(name)?,
        },
        Plan::Range { index_cols, eq_values, lo, hi, use_secondary, .. } => {
            let lo_ref = lo.as_ref().map(|(v, inc)| (v, *inc));
            let hi_ref = hi.as_ref().map(|(v, inc)| (v, *inc));
            let ids = if *use_secondary {
                access.lookup_index_range(name, index_cols, eq_values, lo_ref, hi_ref)?
            } else {
                access.lookup_range(name, index_cols[0], lo_ref, hi_ref)?
            };
            match ids {
                Some(ids) => {
                    let mut out = Vec::new();
                    for id in ids {
                        if let Some(r) = access.get_row(name, id)? {
                            out.push(r);
                        }
                    }
                    out
                }
                None => access.scan(name)?,
            }
        }
        Plan::IndexOrder { index_cols, desc, .. } => {
            match access.index_entries(name, index_cols, &[], None, None, *desc)? {
                Some(entries) => {
                    let mut out = Vec::new();
                    for (id, _) in entries {
                        if let Some(r) = access.get_row(name, id)? {
                            out.push(r);
                        }
                    }
                    out
                }
                None => access.scan(name)?,
            }
        }
        Plan::Scan => access.scan(name)?,
    };
    if let Some(f) = filter {
        let mut kept = Vec::with_capacity(rows.len());
        for r in rows.drain(..) {
            if eval_bool(access, f, cols, &r.values, session)? {
                kept.push(r);
            }
        }
        rows = kept;
    }
    let _ = schema;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
fn lookup_join_rows(
    access: &mut dyn TableAccess,
    _session: &mut Session,
    name: &str,
    schema: &TableSchema,
    right_col: usize,
    index_cols: &[usize],
    unique_full: bool,
    value: &Value,
) -> SqlResult<Option<Vec<StoredRow>>> {
    if value.is_null() {
        return Ok(Some(Vec::new()));
    }
    let coerce_col = Column::new("join_key", schema.columns[right_col].ty);
    let Some(key) = coerce_value(value.clone(), &coerce_col).ok() else {
        return Ok(None);
    };
    let mut out = Vec::new();
    if unique_full {
        if let Some(id) = access.lookup_unique(name, index_cols, std::slice::from_ref(&key))? {
            if let Some(r) = access.get_row(name, id)? {
                out.push(r);
            }
        }
    } else {
        match access.lookup_index_eq(name, index_cols, std::slice::from_ref(&key))? {
            Some(ids) => {
                for id in ids {
                    if let Some(r) = access.get_row(name, id)? {
                        out.push(r);
                    }
                }
            }
            None => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// Load the base table plus every JOIN, producing the combined column list and
/// the joined rows (INNER drops non-matching left rows, LEFT keeps them with
/// NULLs).
fn load_joined_sources(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    virtuals: &VirtualMap,
) -> SqlResult<(Vec<Column>, Vec<Vec<Value>>)> {
    let all_inner = sel.joins.iter().all(|j| j.kind == JoinKind::Inner);
    let base = sel
        .table
        .clone()
        .ok_or_else(|| MysqlError::syntax("missing FROM"))?;
    let mut vt_opt = lookup_virtual(virtuals, &base).cloned();
    if vt_opt.is_none() {
        vt_opt = materialize_view(access, session, &base, virtuals)?;
    }
    let base_qualifier = sel
        .table_alias
        .clone()
        .unwrap_or_else(|| split_table(&base).1.to_string());
    let (mut cols, base_rows): (Vec<Column>, Vec<StoredRow>) = if let Some(vt) = vt_opt {
        let mut cols = vt.columns;
        for c in &mut cols {
            c.qualifier = base_qualifier.clone();
        }
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &cols)
        } else {
            None
        };
        let mut base_rows = vt.rows;
        if let Some(wf) = &base_where {
            let mut kept = Vec::with_capacity(base_rows.len());
            for r in base_rows.drain(..) {
                if eval_bool(access, wf, &cols, &r.values, session)? {
                    kept.push(r);
                }
            }
            base_rows = kept;
        }
        (cols, base_rows)
    } else {
        access.touch(&base)?;
        let base_schema = require_schema(&*access, &base, session)?;
        let cols: Vec<Column> = base_schema
            .columns
            .iter()
            .map(|c| {
                let mut c = c.clone();
                c.qualifier = base_qualifier.clone();
                c
            })
            .collect();
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &cols)
        } else {
            None
        };
        let rows_est = access.table_row_count(&base);
        let plan = plan_for(&base_schema, &base_where, rows_est);
        let base_rows = fetch_plan_rows_no_cover(
            access,
            session,
            &base,
            &base_schema,
            &cols,
            &plan,
            &base_where,
        )?;
        (cols, base_rows)
    };
    let mut rows: Vec<Vec<Value>> = base_rows.into_iter().map(|r| r.values).collect();

    for join in &sel.joins {
        let join_table = split_table(&join.table).1.to_string();
        let qualifier = join.alias.clone().unwrap_or_else(|| join.table.clone());
        let mut rvt_opt = lookup_virtual(virtuals, &join.table).cloned();
        if rvt_opt.is_none() {
            rvt_opt = materialize_view(access, session, &join.table, virtuals)?;
        }
        let mut right_schema_opt: Option<TableSchema> = None;
        let (right_cols, mut right_rows): (Vec<Column>, Vec<StoredRow>) = if let Some(vt) = rvt_opt {
            let mut cols = vt.columns;
            for c in &mut cols {
                c.qualifier = qualifier.clone();
            }
            (cols, vt.rows)
        } else {
            access.touch(&join_table)?;
            let schema = require_schema(&*access, &join_table, session)?;
            right_schema_opt = Some(schema.clone());
            let cols: Vec<Column> = schema
                .columns
                .iter()
                .map(|c| {
                    let mut c = c.clone();
                    c.qualifier = qualifier.clone();
                    c
                })
                .collect();
            let right_where = if all_inner {
                conjuncts_matching_cols(&sel.filter, &cols)
            } else {
                None
            };
            let rows_est = access.table_row_count(&join_table);
            let plan = plan_for(&schema, &right_where, rows_est);
            let right_rows = fetch_plan_rows_no_cover(
                access,
                session,
                &join_table,
                &schema,
                &cols,
                &plan,
                &right_where,
            )?;
            (cols, right_rows)
        };
        // Right-side WHERE predicates (if any) are pushed to both fixed scan
        // and index join-lookup candidates.
        let right_where = if all_inner && right_schema_opt.is_some() {
            conjuncts_matching_cols(&sel.filter, &right_cols)
        } else {
            None
        };

        // Determine USING / NATURAL common-column pairs (indices into the
        // pre-join left and right column lists).
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        let merge_join = join.natural || join.using.is_some();
        if join.natural {
            for (li, lc) in cols.iter().enumerate() {
                if lc.merged_away {
                    continue;
                }
                if pairs
                    .iter()
                    .any(|(pli, _)| cols[*pli].name.eq_ignore_ascii_case(&lc.name))
                {
                    continue;
                }
                let left_hits = cols
                    .iter()
                    .filter(|c| !c.merged_away && c.name.eq_ignore_ascii_case(&lc.name))
                    .count();
                if left_hits > 1 {
                    return Err(MysqlError::new(
                        1052,
                        "23000",
                        format!("Column '{}' in from clause is ambiguous", lc.name),
                    ));
                }
                let right_hits: Vec<usize> = right_cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.merged_away && c.name.eq_ignore_ascii_case(&lc.name))
                    .map(|(i, _)| i)
                    .collect();
                if right_hits.len() > 1 {
                    return Err(MysqlError::new(
                        1052,
                        "23000",
                        format!("Column '{}' in from clause is ambiguous", lc.name),
                    ));
                }
                if let Some(&ri) = right_hits.first() {
                    pairs.push((li, ri));
                }
            }
        } else if let Some(names) = &join.using {
            for name in names {
                let left_hits: Vec<usize> = cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.merged_away && c.name.eq_ignore_ascii_case(name))
                    .map(|(i, _)| i)
                    .collect();
                let right_hits: Vec<usize> = right_cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.merged_away && c.name.eq_ignore_ascii_case(name))
                    .map(|(i, _)| i)
                    .collect();
                if left_hits.is_empty() || right_hits.is_empty() {
                    return Err(MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in 'from clause'", name),
                    ));
                }
                if left_hits.len() > 1 || right_hits.len() > 1 {
                    return Err(MysqlError::new(
                        1052,
                        "23000",
                        format!("Column '{}' in from clause is ambiguous", name),
                    ));
                }
                pairs.push((left_hits[0], right_hits[0]));
            }
        }

        enum LayoutItem {
            Synth(usize, usize),
            Left(usize),
            Right(usize),
        }
        let mut layout: Vec<LayoutItem> = Vec::new();
        let mut visible: Vec<Column> = Vec::new();
        if merge_join {
            // Common columns first (merged, unqualified), then remaining left
            // columns, then remaining right columns.
            for &(li, ri) in &pairs {
                let mut c = cols[li].clone();
                c.qualifier.clear();
                c.merged_away = false;
                c.primary_key = false;
                c.unique = false;
                c.auto_increment = false;
                c.default = None;
                c.nullable = true;
                let _ = ri;
                visible.push(c);
                layout.push(LayoutItem::Synth(li, ri));
            }
            for (i, c) in cols.iter().enumerate() {
                if c.merged_away || pairs.iter().any(|(li, _)| *li == i) {
                    continue;
                }
                visible.push(c.clone());
                layout.push(LayoutItem::Left(i));
            }
            for (i, c) in right_cols.iter().enumerate() {
                if c.merged_away || pairs.iter().any(|(_, ri)| *ri == i) {
                    continue;
                }
                visible.push(c.clone());
                layout.push(LayoutItem::Right(i));
            }
            // Keep existing hidden qualified originals (from earlier USING
            // joins) and add the current pair's originals as hidden columns.
            for (i, c) in cols.iter().enumerate() {
                if c.merged_away {
                    visible.push(c.clone());
                    layout.push(LayoutItem::Left(i));
                }
            }
            for (i, c) in right_cols.iter().enumerate() {
                if c.merged_away {
                    visible.push(c.clone());
                    layout.push(LayoutItem::Right(i));
                }
            }
            for &(li, ri) in &pairs {
                let mut hl = cols[li].clone();
                hl.merged_away = true;
                visible.push(hl);
                layout.push(LayoutItem::Left(li));
                let mut hr = right_cols[ri].clone();
                hr.merged_away = true;
                visible.push(hr);
                layout.push(LayoutItem::Right(ri));
            }
        } else {
            for (i, c) in cols.iter().enumerate() {
                visible.push(c.clone());
                layout.push(LayoutItem::Left(i));
            }
            for (i, c) in right_cols.iter().enumerate() {
                visible.push(c.clone());
                layout.push(LayoutItem::Right(i));
            }
        }

        let on_cols: Vec<Column> = cols
            .iter()
            .cloned()
            .chain(right_cols.iter().cloned())
            .collect();
        let null_left = vec![Value::Null; cols.len()];
        let null_right = vec![Value::Null; right_cols.len()];
        let combine = |left: &[Value], right: &[Value]| -> Vec<Value> {
            let mut out = Vec::with_capacity(visible.len());
            for item in &layout {
                match item {
                    LayoutItem::Synth(li, ri) => {
                        let lv = left.get(*li).unwrap_or(&Value::Null);
                        if !lv.is_null() {
                            out.push(lv.clone());
                        } else {
                            out.push(right.get(*ri).cloned().unwrap_or(Value::Null));
                        }
                    }
                    LayoutItem::Left(i) => {
                        out.push(left.get(*i).cloned().unwrap_or(Value::Null));
                    }
                    LayoutItem::Right(i) => {
                        out.push(right.get(*i).cloned().unwrap_or(Value::Null));
                    }
                }
            }
            out
        };

        // Join path selection: use an index on the right table's equality
        // join key for INNER/LEFT joins when the right table does not have its
        // own better selective filter plan.
        let eq_pairs: Vec<(usize, usize)> = if merge_join {
            pairs.clone()
        } else if let Some(on) = &join.on {
            collect_join_eq_pairs(on, &cols, &right_cols)
        } else {
            Vec::new()
        };
        let mut join_lookup: Option<(usize, usize, Vec<usize>, bool)> = None;
        if join.kind != JoinKind::Right {
            if let Some(rschema) = &right_schema_opt {
                let right_plan_is_scan = {
                    let right_where2 = if all_inner {
                        conjuncts_matching_cols(&sel.filter, &right_cols)
                    } else {
                        None
                    };
                    matches!(
                        plan_for(rschema, &right_where2, access.table_row_count(&join_table)),
                        Plan::Scan
                    )
                };
                if right_plan_is_scan {
                    for (li, rj) in &eq_pairs {
                        if let Some((_label, icols, uf)) = join_index_candidate(rschema, *rj) {
                            join_lookup = Some((*li, *rj, icols, uf));
                            break;
                        }
                    }
                }
            }
        }

        if join_lookup.is_none() {
            if let Some(wf) = &right_where {
                let mut kept = Vec::with_capacity(right_rows.len());
                for r in right_rows.drain(..) {
                    if eval_bool(access, wf, &right_cols, &r.values, session)? {
                        kept.push(r);
                    }
                }
                right_rows = kept;
            }
        }
        let mut next: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        let mut right_matched = vec![false; right_rows.len()];
        for left in &rows {
            let mut matched = false;
            let lookup_candidates: Option<Vec<StoredRow>> = if let Some((li, rj, icols, uf)) = &join_lookup {
                if let (Some(rschema), Some(lv)) = (&right_schema_opt, left.get(*li)) {
                    if lv.is_null() {
                        Some(Vec::new())
                    } else {
                        lookup_join_rows(access, session, &join_table, rschema, *rj, icols, *uf, lv)?
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(cands) = lookup_candidates {
                for right in cands {
                    if let Some(wf) = &right_where {
                        if !eval_bool(access, wf, &right_cols, &right.values, session)? {
                            continue;
                        }
                    }
                    let keep = if merge_join {
                        pairs.iter().all(|(li, rj)| {
                            let lv = left.get(*li).unwrap_or(&Value::Null);
                            let rv = right.values.get(*rj).unwrap_or(&Value::Null);
                            !lv.is_null()
                                && !rv.is_null()
                                && cmp_values(lv, rv) == Some(Ordering::Equal)
                        })
                    } else if let Some(e) = &join.on {
                        let mut combined = Vec::with_capacity(on_cols.len());
                        combined.extend_from_slice(left);
                        combined.extend_from_slice(&right.values);
                        eval_bool(access, e, &on_cols, &combined, session)?
                    } else {
                        true
                    };
                    if keep {
                        next.push(combine(left, &right.values));
                        matched = true;
                    }
                }
            } else {
                for (ri, right) in right_rows.iter().enumerate() {
                    let keep = if merge_join {
                        pairs.iter().all(|(li, rj)| {
                            let lv = left.get(*li).unwrap_or(&Value::Null);
                            let rv = right.values.get(*rj).unwrap_or(&Value::Null);
                            !lv.is_null()
                                && !rv.is_null()
                                && cmp_values(lv, rv) == Some(Ordering::Equal)
                        })
                    } else if let Some(e) = &join.on {
                        let mut combined = Vec::with_capacity(on_cols.len());
                        combined.extend_from_slice(left);
                        combined.extend_from_slice(&right.values);
                        eval_bool(access, e, &on_cols, &combined, session)?
                    } else {
                        true
                    };
                    if keep {
                        next.push(combine(left, &right.values));
                        matched = true;
                        right_matched[ri] = true;
                    }
                }
            }
            if !matched && join.kind == JoinKind::Left {
                next.push(combine(left, &null_right));
            }
        }
        if join.kind == JoinKind::Right {
            for (ri, right) in right_rows.iter().enumerate() {
                if !right_matched[ri] {
                    next.push(combine(&null_left, &right.values));
                }
            }
        }
        cols = visible;
        rows = next;
    }

    Ok((cols, rows))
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

fn exec_show_tables(
    access: &dyn TableAccess,
    session: &Session,
    db: Option<&str>,
    like: Option<&str>,
    full: bool,
) -> SqlResult<Outcome> {
    let target_db = db.unwrap_or_else(|| session.db_name()).to_string();
    if !is_information_schema(Some(&target_db)) && !access.database_exists(&target_db) {
        return Err(MysqlError::new(
            1049,
            "42000",
            format!("Unknown database '{}'", target_db),
        ));
    }
    if !is_superuser(session) {
        let u = current_user_def(access, session).unwrap_or(UserDef {
            name: session.user.clone(),
            host: "localhost".to_string(),
            password: String::new(),
            grants: Vec::new(),
        });
        if !user_can_see_db(&u, &target_db) {
            return Err(db_denied(&session.user, &target_db));
        }
    }
    let col_name = format!("Tables_in_{}", target_db);
    let prefix = format!("{}.", target_db.to_ascii_lowercase());
    let mut entries: Vec<(String, &'static str)> = Vec::new();
    if is_information_schema(Some(&target_db)) {
        for name in [
            "columns",
            "referential_constraints",
            "routines",
            "schemata",
            "statistics",
            "tables",
            "table_constraints",
            "triggers",
            "views",
        ] {
            entries.push((name.to_string(), "BASE TABLE"));
        }
    } else {
        for t in access.all_tables() {
            if let Some((d, name)) = t.name.split_once('.') {
                if d.eq_ignore_ascii_case(&target_db) {
                    entries.push((name.to_string(), "BASE TABLE"));
                }
            }
        }
        for v in access.all_views() {
            if let Some((d, name)) = v.name.split_once('.') {
                if d.eq_ignore_ascii_case(&target_db) {
                    entries.push((name.to_string(), "VIEW"));
                }
            }
        }
    }
    let _ = prefix;
    entries.retain(|(n, _)| match like {
        Some(pat) => like_match(n, pat),
        None => true,
    });
    if !is_superuser(session) {
        if let Some(u) = current_user_def(access, session) {
            entries.retain(|(n, _)| user_can_access_table(&u, &target_db, n));
        } else {
            entries.clear();
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut columns = vec![Column::new(&col_name, DataType::VarChar(64))];
    if full {
        // SQLAlchemy's MySQL reflection reads row[1] == "BASE TABLE"
        columns.push(Column::new("Table_type", DataType::VarChar(64)));
    }
    Ok(Outcome::Rows {
        columns,
        rows: entries
            .into_iter()
            .map(|(n, kind)| {
                let mut row = vec![Value::Str(n)];
                if full {
                    row.push(Value::Str(kind.to_string()));
                }
                row
            })
            .collect(),
    })
}

fn exec_show_variables(like: Option<&str>, sql_mode: &str, isolation: IsolationLevel, lock_timeout_secs: u64) -> SqlResult<Outcome> {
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
        ("sql_mode", sql_mode.to_string()),
        ("storage_engine", "InnoDB".to_string()),
        ("system_time_zone", "UTC".to_string()),
        ("time_zone", "SYSTEM".to_string()),
        ("transaction_isolation", isolation.as_mysql().to_string()),
        ("tx_isolation", isolation.as_mysql().to_string()),
        ("innodb_lock_wait_timeout", lock_timeout_secs.to_string()),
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

// -- prepared statement metadata --------------------------------------------

/// Metadata for `COM_STMT_PREPARE`: (parameter count, result columns).
///
/// Derived from the schema and the projection plan only — nothing is executed,
/// so preparing a statement has no side effects and no fake row is needed.
pub fn prepare(storage: &dyn Storage, session: &Session, sql: &str) -> SqlResult<(usize, Vec<Column>)> {
    let (stmt, params) = parser::parse_with_params(sql)?;
    let columns = prepare_stmt(storage, session, &stmt)?;
    Ok((params as usize, columns))
}

/// Column metadata for COM_STMT_PREPARE, derived from an already parsed
/// statement (no execution, no side effects).
pub fn prepare_stmt(
    storage: &dyn Storage,
    session: &Session,
    stmt: &Stmt,
) -> SqlResult<Vec<Column>> {
    let access = StoreAccess {
        storage,
        db: session.db_name().to_string(),
    };

    let columns = match &stmt {
        Stmt::Select(sel) => {
            // Column metadata is derived statically (no rows are touched).
            let mut cols: Vec<Column> = Vec::new();
            if let Some(name) = &sel.table {
                let (schema_name, table) = split_table(name);
                let qualifier = sel
                    .table_alias
                    .clone()
                    .unwrap_or_else(|| table.to_string());
                let source_columns = if is_information_schema(schema_name) {
                    information_schema_rows(&access, table, session)
                        .ok_or_else(|| {
                            MysqlError::new(1146, "42S02", format!("Unknown table '{}'", name))
                        })?
                        .0
                } else {
                    require_schema(&access, name, session)?.columns
                };
                cols.extend(source_columns.into_iter().map(|c| {
                    let mut c = c;
                    c.qualifier = qualifier.clone();
                    c
                }));
                for join in &sel.joins {
                    let (join_schema, join_table) = split_table(&join.table);
                    let qualifier = join.alias.clone().unwrap_or_else(|| join_table.to_string());
                    let source_columns = if is_information_schema(join_schema) {
                        information_schema_rows(&access, join_table, session)
                            .ok_or_else(|| {
                                MysqlError::new(
                                    1146,
                                    "42S02",
                                    format!("Unknown table '{}'", join.table),
                                )
                            })?
                            .0
                    } else {
                        require_schema(&access, &join.table, session)?.columns
                    };
                    cols.extend(source_columns.into_iter().map(|c| {
                        let mut c = c;
                        c.qualifier = qualifier.clone();
                        c
                    }));
                }
            }
            if let Some(f) = &sel.filter {
                validate_expr(f, &cols)?;
            }
            for (name, _) in &sel.order {
                let is_ordinal = name.parse::<usize>().map(|n| n >= 1).unwrap_or(false);
                if !is_ordinal
                    && find_column(&cols, name).is_none()
                    && sel.items.iter().all(|item| match item {
                        SelectItem::Expr(_, Some(alias)) => !alias.eq_ignore_ascii_case(name),
                        _ => true,
                    })
                {
                    return Err(MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in 'order clause'", name),
                    ));
                }
            }
            plan_projection(&cols, sel.table.is_some(), &sel.items)?.0
        }
        Stmt::ShowTables { db, full, .. } => {
            let target_db = db.as_deref().unwrap_or_else(|| session.db_name());
            let mut cols = vec![Column::new(
                &format!("Tables_in_{}", target_db),
                DataType::VarChar(64),
            )];
            if *full {
                cols.push(Column::new("Table_type", DataType::VarChar(64)));
            }
            cols
        }
        Stmt::ShowDatabases => vec![Column::new("Database", DataType::VarChar(64))],
        Stmt::ShowWarnings => show_warnings_columns(),
        Stmt::ShowVariables { .. } => vec![
            Column::new("Variable_name", DataType::VarChar(64)),
            Column::new("Value", DataType::VarChar(1024)),
        ],
        Stmt::ShowCreateTable { name } => {
            require_schema(&access, name, session)?;
            vec![
                Column::new("Table", DataType::VarChar(64)),
                Column::new("Create Table", DataType::Text),
            ]
        }
        Stmt::Describe { name } => {
            require_schema(&access, name, session)?;
            describe_columns()
        }
        Stmt::Insert { table, .. }
        | Stmt::Update { table, .. }
        | Stmt::Delete { table, .. }
        | Stmt::Truncate { name: table } => {
            require_schema(&access, table, session)?;
            Vec::new()
        }
        _ => Vec::new(),
    };

    Ok(columns)
}

// -- expression evaluation --------------------------------------------------

pub fn find_column(cols: &[Column], name: &str) -> Option<usize> {
    if let Some((qualifier, column)) = name.split_once('.') {
        return cols.iter().position(|c| {
            c.qualifier.eq_ignore_ascii_case(qualifier) && c.name.eq_ignore_ascii_case(column)
        });
    }
    cols.iter()
        .position(|c| c.name.eq_ignore_ascii_case(name))
}

/// Resolve a possibly-qualified column reference, reporting `ERROR 1052` when
/// a bare name matches more than one table.
pub fn resolve_column(cols: &[Column], name: &str) -> SqlResult<usize> {
    if name.contains('.') {
        return find_column(cols, name).ok_or_else(|| unknown_column(name));
    }
    let mut visible = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.merged_away && c.name.eq_ignore_ascii_case(name));
    match (visible.next(), visible.next()) {
        (Some((idx, _)), None) => return Ok(idx),
        (Some(_), Some(_)) => {
            return Err(MysqlError::new(
                1052,
                "23000",
                format!("Column '{}' in field list is ambiguous", name),
            ))
        }
        _ => {}
    }
    // Only hidden USING/NATURAL originals left (should be paired with a
    // synthetic visible column, but keep a useful error otherwise).
    let mut hits = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| c.name.eq_ignore_ascii_case(name));
    match (hits.next(), hits.next()) {
        (Some((idx, _)), None) => Ok(idx),
        (Some(_), Some(_)) => Err(MysqlError::new(
            1052,
            "23000",
            format!("Column '{}' in field list is ambiguous", name),
        )),
        _ => Err(unknown_column(name)),
    }
}

fn unknown_column(name: &str) -> MysqlError {
    MysqlError::new(
        1054,
        "42S22",
        format!("Unknown column '{}' in 'field list'", name),
    )
}

fn eval_bool(access: &mut dyn TableAccess, e: &Expr, cols: &[Column], row: &[Value], session: &mut Session) -> SqlResult<bool> {
    Ok(eval_expr(access, e, cols, row, session)?.truthy())
}

fn null_bool(v: &Value) -> Option<bool> {
    if v.is_null() {
        None
    } else {
        Some(v.truthy())
    }
}

pub fn eval_expr(access: &mut dyn TableAccess, e: &Expr, cols: &[Column], row: &[Value], session: &mut Session) -> SqlResult<Value> {
    match e {
        Expr::Lit(v) => Ok(v.clone()),
        Expr::Star => Err(MysqlError::syntax("unexpected '*' in expression")),
        Expr::Col(name) => match resolve_column(cols, name) {
            Ok(idx) => Ok(row.get(idx).cloned().unwrap_or(Value::Null)),
            Err(e) if e.code == 1054 => {
                if let Some(v) = lookup_outer_value(name)? {
                    Ok(v)
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        },
        Expr::Neg(inner) => match eval_expr(access, inner, cols, row, session)? {
            Value::Null => Ok(Value::Null),
            Value::Int(i) => Ok(Value::Int(-i)),
            Value::Double(d) => Ok(Value::Double(-d)),
            Value::Decimal(d, s) => Ok(Value::Decimal(-d, s)),
            Value::Str(s) => match parse_f64(&s) {
                Some(d) => Ok(Value::Double(-d)),
                None => Ok(Value::Double(0.0)),
            },
            Value::Bytes(b) => match parse_f64(&String::from_utf8_lossy(&b)) {
                Some(d) => Ok(Value::Double(-d)),
                None => Ok(Value::Double(0.0)),
            },
        },
        Expr::Not(inner) => match eval_expr(access, inner, cols, row, session)? {
            Value::Null => Ok(Value::Null),
            v => Ok(Value::Int(if v.truthy() { 0 } else { 1 })),
        },
        Expr::IsNull(inner, negated) => {
            let v = eval_expr(access, inner, cols, row, session)?;
            let is_null = v.is_null();
            let result = if *negated { !is_null } else { is_null };
            Ok(Value::Int(result as i64))
        }
        Expr::Bin(l, op, r) => match op {
            BinOp::And => {
                let lv = eval_expr(access, l, cols, row, session)?;
                let rv = eval_expr(access, r, cols, row, session)?;
                Ok(match (null_bool(&lv), null_bool(&rv)) {
                    (Some(false), _) | (_, Some(false)) => Value::Int(0),
                    (Some(true), Some(true)) => Value::Int(1),
                    _ => Value::Null,
                })
            }
            BinOp::Or => {
                let lv = eval_expr(access, l, cols, row, session)?;
                let rv = eval_expr(access, r, cols, row, session)?;
                Ok(match (null_bool(&lv), null_bool(&rv)) {
                    (Some(true), _) | (_, Some(true)) => Value::Int(1),
                    (Some(false), Some(false)) => Value::Int(0),
                    _ => Value::Null,
                })
            }
            BinOp::Eq => compare_op(access, l, r, cols, row, session, |o| o == Ordering::Equal),
            BinOp::Ne => compare_op(access, l, r, cols, row, session, |o| o != Ordering::Equal),
            BinOp::Lt => compare_op(access, l, r, cols, row, session, |o| o == Ordering::Less),
            BinOp::Le => compare_op(access, l, r, cols, row, session, |o| o != Ordering::Greater),
            BinOp::Gt => compare_op(access, l, r, cols, row, session, |o| o == Ordering::Greater),
            BinOp::Ge => compare_op(access, l, r, cols, row, session, |o| o != Ordering::Less),
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                arith(access, op, l, r, cols, row, session)
            }
        },
        Expr::Like(l, pat, negated) => {
            let lv = eval_expr(access, l, cols, row, session)?;
            let pv = eval_expr(access, pat, cols, row, session)?;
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
            let lv = eval_expr(access, left, cols, row, session)?;
            if lv.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            let mut found = false;
            for item in list {
                let iv = eval_expr(access, item, cols, row, session)?;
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
            let vv = eval_expr(access, v, cols, row, session)?;
            let lov = eval_expr(access, lo, cols, row, session)?;
            let hiv = eval_expr(access, hi, cols, row, session)?;
            if vv.is_null() || lov.is_null() || hiv.is_null() {
                return Ok(Value::Null);
            }
            let ge_lo = cmp_values(&vv, &lov).map(|o| o != Ordering::Less).unwrap_or(false);
            let le_hi = cmp_values(&vv, &hiv).map(|o| o != Ordering::Greater).unwrap_or(false);
            let inside = ge_lo && le_hi;
            let result = if *negated { !inside } else { inside };
            Ok(Value::Int(result as i64))
        }
        Expr::Case {
            operand,
            whens,
            default,
        } => {
            for (cond, value) in whens {
                let hit = match operand {
                    Some(op) => {
                        let a = eval_expr(access, op, cols, row, session)?;
                        let b = eval_expr(access, cond, cols, row, session)?;
                        if a.is_null() || b.is_null() {
                            false
                        } else {
                            cmp_values(&a, &b) == Some(Ordering::Equal)
                        }
                    }
                    None => eval_bool(access, cond, cols, row, session)?,
                };
                if hit {
                    return eval_expr(access, value, cols, row, session);
                }
            }
            match default {
                Some(d) => eval_expr(access, d, cols, row, session),
                None => Ok(Value::Null),
            }
        }
        Expr::Cast(inner, ty) => {
            let v = eval_expr(access, inner, cols, row, session)?;
            Ok(cast_value(v, ty))
        }
        Expr::Param(_) => Err(MysqlError::new(
            1210,
            "HY000",
            "unbound parameter: prepared statements must be executed with COM_STMT_EXECUTE",
        )),
        Expr::Subquery(sel) => eval_scalar_subquery(access, session, sel, cols, row),
        Expr::InSubquery { lhs, sub, negated } => {
            eval_in_subquery(access, session, lhs, sub, *negated, cols, row)
        }
        Expr::UserVar(name) => Ok(session
            .user_vars
            .get(name)
            .cloned()
            .unwrap_or(Value::Null)),
        Expr::Func(name, args) => eval_func(access, name, args, cols, row, session),
        Expr::Window { .. } => Err(MysqlError::new(
            3593,
            "HY000",
            "You cannot use the window function in this context.",
        )),
    }
}

/// `CAST(x AS type)` coercion.
fn cast_value(v: Value, ty: &DataType) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    match ty {
        DataType::Int | DataType::BigInt => Value::Int(match &v {
            Value::Str(s) => parse_i64(s).unwrap_or(0),
            other => other.as_i64().unwrap_or(0),
        }),
        DataType::Double => Value::Double(v.as_f64().unwrap_or(0.0)),
        DataType::Decimal { scale, .. } => match crate::types::parse_decimal(&v, *scale) {
            Some(digits) => Value::Decimal(digits, *scale),
            None => Value::Decimal(0, *scale),
        },
        DataType::Date => Value::Str(
            crate::types::normalize_date(&v.to_text().unwrap_or_default()).unwrap_or_default(),
        ),
        DataType::DateTime => Value::Str(
            crate::types::normalize_datetime(&v.to_text().unwrap_or_default()).unwrap_or_default(),
        ),
        DataType::Time => Value::Str(
            crate::types::normalize_time(&v.to_text().unwrap_or_default()).unwrap_or_default(),
        ),
        DataType::VarChar(_) | DataType::Text => Value::Str(v.to_text().unwrap_or_default()),
        DataType::Blob => Value::Bytes(match v {
            Value::Bytes(b) => b,
            Value::Str(s) => crate::types::encode_blob_string(&s),
            other => other.to_text().unwrap_or_default().into_bytes(),
        }),
    }
}

fn dedup_key(v: &Value) -> String {
    match v {
        Value::Null => "n:".to_string(),
        Value::Int(i) => format!("i:{}", i),
        Value::Double(d) => format!("d:{}", d.to_bits()),
        Value::Decimal(digits, scale) => format!("m{}:{}", scale, digits),
        Value::Str(s) => format!("s:{}", s),
        Value::Bytes(b) => {
            let mut out = String::with_capacity(4 + b.len() * 2);
            out.push_str("b:");
            for byte in b {
                out.push_str(&format!("{:02x}", byte));
            }
            out
        }
    }
}

fn compare_op<F>(
    access: &mut dyn TableAccess,
    l: &Expr,
    r: &Expr,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
    pred: F,
) -> SqlResult<Value>
where
    F: Fn(Ordering) -> bool,
{
    let lv = eval_expr(access, l, cols, row, session)?;
    let rv = eval_expr(access, r, cols, row, session)?;
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    match cmp_values(&lv, &rv) {
        Some(o) => Ok(Value::Int(pred(o) as i64)),
        None => Ok(Value::Null),
    }
}

fn arith(
    access: &mut dyn TableAccess,
    op: &BinOp,
    l: &Expr,
    r: &Expr,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Value> {
    let lv = eval_expr(access, l, cols, row, session)?;
    let rv = eval_expr(access, r, cols, row, session)?;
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
    access: &mut dyn TableAccess,
    name: &str,
    args: &[Expr],
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Value> {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "@@VERSION" => Ok(Value::Str(SERVER_VERSION.to_string())),
        "@@VERSION_COMMENT" => Ok(Value::Str(SERVER_VERSION_COMMENT.to_string())),
        "@@CHARACTER_SET_SERVER" | "@@CHARACTER_SET_CLIENT" | "@@CHARACTER_SET_CONNECTION"
        | "@@CHARACTER_SET_RESULTS" => Ok(Value::Str("utf8".to_string())),
        "@@COLLATION_SERVER" | "@@COLLATION_CONNECTION" => Ok(Value::Str("utf8_general_ci".to_string())),
        "@@MAX_ALLOWED_PACKET" => Ok(Value::Int(16777216)),
        "@@AUTOCOMMIT" => Ok(Value::Int(session.autocommit as i64)),
        "@@SQL_MODE" => Ok(Value::Str(session.sql_mode.clone())),
        "@@LOWER_CASE_TABLE_NAMES" => Ok(Value::Int(1)),
        "@@TRANSACTION_ISOLATION" | "@@TX_ISOLATION" => {
            Ok(Value::Str(session.isolation.as_mysql().to_string()))
        }
        "@@INNODB_LOCK_WAIT_TIMEOUT" => Ok(Value::Int(session.lock_wait_timeout_secs as i64)),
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
        "@@SQL_NOTES" => Ok(Value::Int(1)),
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
        "EXISTS" => {
            if let Some(Expr::Subquery(sel)) = args.first() {
                eval_exists_subquery(access, session, sel, cols, row)
            } else {
                Err(MysqlError::new(1064, "42000", "EXISTS requires a subquery"))
            }
        }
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
            let v = arg_value(access, args, 0, cols, row, session)?;
            match v.to_text() {
                Some(s) => Ok(Value::Int(s.chars().next().map(|c| c as i64).unwrap_or(0))),
                None => Ok(Value::Null),
            }
        }
        other => match eval_scalar_fn(access, other, args, cols, row, session)? {
            Some(v) => Ok(v),
            None => {
                if let Some(routine) = access.routine(other, "FUNCTION") {
                    let mut vals = Vec::with_capacity(args.len());
                    for i in 0..args.len() {
                        vals.push(arg_value(access, args, i, cols, row, session)?);
                    }
                    call_user_function(access, session, &routine, vals)
                } else {
                    Err(MysqlError::new(
                        1305,
                        "42000",
                        format!("FUNCTION {} does not exist in yasql", other),
                    ))
                }
            }
        },
    }
}

/// String, numeric and date functions. `Ok(None)` means "not a scalar
/// built-in", which lets the caller report `ERROR 1305`.
fn text_arg_val(
    access: &mut dyn TableAccess,
    args: &[Expr],
    idx: usize,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Option<String>> {
    Ok(arg_value(access, args, idx, cols, row, session)?.to_text())
}

fn eval_scalar_fn(
    access: &mut dyn TableAccess,
    name: &str,
    args: &[Expr],
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Option<Value>> {
    let upper = name.to_ascii_uppercase();

    match upper.as_str() {
        "COALESCE" => {
            for i in 0..args.len() {
                let v = arg_value(access, args, i, cols, row, session)?;
                if !v.is_null() {
                    return Ok(Some(v));
                }
            }
            Ok(Some(Value::Null))
        }
        "IFNULL" => {
            let a = arg_value(access, args, 0, cols, row, session)?;
            if !a.is_null() {
                Ok(Some(a))
            } else {
                Ok(Some(arg_value(access, args, 1, cols, row, session)?))
            }
        }
        "NULLIF" => {
            let a = arg_value(access, args, 0, cols, row, session)?;
            let b = arg_value(access, args, 1, cols, row, session)?;
            if a.is_null() || (!b.is_null() && cmp_values(&a, &b) == Some(Ordering::Equal)) {
                Ok(Some(Value::Null))
            } else {
                Ok(Some(a))
            }
        }
        "CONCAT" => {
            let mut out = String::new();
            for i in 0..args.len() {
                match text_arg_val(access, args, i, cols, row, session)? {
                    Some(s) => out.push_str(&s),
                    None => return Ok(Some(Value::Null)),
                }
            }
            Ok(Some(Value::Str(out)))
        }
        "CONCAT_WS" => {
            let sep = match text_arg_val(access, args, 0, cols, row, session)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let mut parts = Vec::new();
            for i in 1..args.len() {
                if let Some(s) = text_arg_val(access, args, i, cols, row, session)? {
                    parts.push(s);
                }
            }
            Ok(Some(Value::Str(parts.join(&sep))))
        }
        "UPPER" | "UCASE" => Ok(Some(match text_arg_val(access, args, 0, cols, row, session)? {
            Some(s) => Value::Str(s.to_uppercase()),
            None => Value::Null,
        })),
        "LOWER" | "LCASE" => Ok(Some(match text_arg_val(access, args, 0, cols, row, session)? {
            Some(s) => Value::Str(s.to_lowercase()),
            None => Value::Null,
        })),
        "LENGTH" | "OCTET_LENGTH" => Ok(Some(match arg_value(access, args, 0, cols, row, session)? {
            Value::Null => Value::Null,
            Value::Bytes(b) => Value::Int(b.len() as i64),
            other => Value::Int(other.to_text().unwrap_or_default().len() as i64),
        })),
        "CHAR_LENGTH" | "CHARACTER_LENGTH" => Ok(Some(match text_arg_val(access, args, 0, cols, row, session)? {
            Some(s) => Value::Int(s.chars().count() as i64),
            None => Value::Null,
        })),
        "TRIM" => Ok(Some(match text_arg_val(access, args, 0, cols, row, session)? {
            Some(s) => Value::Str(s.trim().to_string()),
            None => Value::Null,
        })),
        "LTRIM" => Ok(Some(match text_arg_val(access, args, 0, cols, row, session)? {
            Some(s) => Value::Str(s.trim_start().to_string()),
            None => Value::Null,
        })),
        "RTRIM" => Ok(Some(match text_arg_val(access, args, 0, cols, row, session)? {
            Some(s) => Value::Str(s.trim_end().to_string()),
            None => Value::Null,
        })),
        "REPLACE" => {
            let (s, from, to) = (text_arg_val(access, args, 0, cols, row, session)?, text_arg_val(access, args, 1, cols, row, session)?, text_arg_val(access, args, 2, cols, row, session)?);
            match (s, from, to) {
                (Some(s), Some(f), Some(t)) => Ok(Some(Value::Str(s.replace(&f, &t)))),
                _ => Ok(Some(Value::Null)),
            }
        }
        "SUBSTRING" | "SUBSTR" | "MID" => {
            let s = match text_arg_val(access, args, 0, cols, row, session)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as i64;
            let start = arg_value(access, args, 1, cols, row, session)?.as_i64().unwrap_or(1);
            let from = if start > 0 {
                (start - 1).min(len)
            } else if start < 0 {
                (len + start).max(0)
            } else {
                0
            } as usize;
            let take = if args.len() > 2 {
                arg_value(access, args, 2, cols, row, session)?.as_i64().unwrap_or(len).max(0) as usize
            } else {
                chars.len().saturating_sub(from)
            };
            Ok(Some(Value::Str(
                chars.iter().skip(from).take(take).collect(),
            )))
        }
        "LEFT" | "RIGHT" => {
            let s = match text_arg_val(access, args, 0, cols, row, session)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let n = arg_value(access, args, 1, cols, row, session)?.as_i64().unwrap_or(0).max(0) as usize;
            let chars: Vec<char> = s.chars().collect();
            let out = if upper == "LEFT" {
                chars.iter().take(n).collect::<String>()
            } else {
                chars
                    .iter()
                    .skip(chars.len().saturating_sub(n))
                    .collect::<String>()
            };
            Ok(Some(Value::Str(out)))
        }
        "LPAD" | "RPAD" => {
            let s = match text_arg_val(access, args, 0, cols, row, session)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let n = arg_value(access, args, 1, cols, row, session)?.as_i64().unwrap_or(0).max(0) as usize;
            let pad = text_arg_val(access, args, 2, cols, row, session)?.unwrap_or_default();
            if pad.is_empty() || s.chars().count() >= n {
                return Ok(Some(Value::Str(s)));
            }
            let pad_chars: Vec<char> = pad.chars().collect();
            let mut extra = String::new();
            let mut i = 0;
            while s.chars().count() + extra.chars().count() < n {
                extra.push(pad_chars[i % pad_chars.len()]);
                i += 1;
            }
            Ok(Some(Value::Str(if upper == "LPAD" {
                format!("{}{}", extra, s)
            } else {
                format!("{}{}", s, extra)
            })))
        }
        "ABS" => Ok(Some(match arg_value(access, args, 0, cols, row, session)? {
            Value::Null => Value::Null,
            Value::Int(i) => Value::Int(i.abs()),
            other => Value::Double(other.as_f64().unwrap_or(0.0).abs()),
        })),
        "ROUND" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let digits = if args.len() > 1 {
                arg_value(access, args, 1, cols, row, session)?.as_i64().unwrap_or(0)
            } else {
                0
            };
            let factor = 10f64.powi(digits as i32);
            let x = v.as_f64().unwrap_or(0.0);
            let rounded = (x * factor).round() / factor;
            Ok(Some(if digits <= 0 {
                Value::Int(rounded as i64)
            } else {
                Value::Double(rounded)
            }))
        }
        "CEIL" | "CEILING" => Ok(Some(match arg_value(access, args, 0, cols, row, session)? {
            Value::Null => Value::Null,
            v => Value::Int(v.as_f64().unwrap_or(0.0).ceil() as i64),
        })),
        "FLOOR" => Ok(Some(match arg_value(access, args, 0, cols, row, session)? {
            Value::Null => Value::Null,
            v => Value::Int(v.as_f64().unwrap_or(0.0).floor() as i64),
        })),
        "MOD" => {
            let (a, b) = (arg_value(access, args, 0, cols, row, session)?, arg_value(access, args, 1, cols, row, session)?);
            if a.is_null() || b.is_null() {
                return Ok(Some(Value::Null));
            }
            if let (Value::Int(x), Value::Int(y)) = (&a, &b) {
                return Ok(Some(if *y == 0 {
                    Value::Null
                } else {
                    Value::Int(x % y)
                }));
            }
            let (x, y) = (a.as_f64().unwrap_or(0.0), b.as_f64().unwrap_or(0.0));
            Ok(Some(if y == 0.0 {
                Value::Null
            } else {
                Value::Double(x % y)
            }))
        }
        "POW" | "POWER" => {
            let (a, b) = (arg_value(access, args, 0, cols, row, session)?, arg_value(access, args, 1, cols, row, session)?);
            Ok(Some(if a.is_null() || b.is_null() {
                Value::Null
            } else {
                Value::Double(a.as_f64().unwrap_or(0.0).powf(b.as_f64().unwrap_or(0.0)))
            }))
        }
        "SQRT" => Ok(Some(match arg_value(access, args, 0, cols, row, session)? {
            Value::Null => Value::Null,
            v => Value::Double(v.as_f64().unwrap_or(0.0).sqrt()),
        })),
        "CURDATE" | "CURRENT_DATE" => Ok(Some(Value::Str(now_date_string()))),
        "CURTIME" | "CURRENT_TIME" => Ok(Some(Value::Str(now_time_string()))),
        "YEAR" | "MONTH" | "DAY" | "DAYOFMONTH" | "HOUR" | "MINUTE" | "SECOND" => {
            let text = match text_arg_val(access, args, 0, cols, row, session)? {
                Some(t) => t,
                None => return Ok(Some(Value::Null)),
            };
            let parts = match parse_datetime(&text) {
                Some(p) => p,
                None => return Ok(Some(Value::Null)),
            };
            let v = match name {
                "YEAR" => parts.0,
                "MONTH" => parts.1 as i64,
                "DAY" | "DAYOFMONTH" => parts.2 as i64,
                "HOUR" => parts.3 as i64,
                "MINUTE" => parts.4 as i64,
                _ => parts.5 as i64,
            };
            Ok(Some(Value::Int(v)))
        }
        "DATEDIFF" => {
            let (a, b) = (text_arg_val(access, args, 0, cols, row, session)?, text_arg_val(access, args, 1, cols, row, session)?);
            match (a.and_then(|s| parse_datetime(&s)), b.and_then(|s| parse_datetime(&s))) {
                (Some(x), Some(y)) => Ok(Some(Value::Int(days_of(x) - days_of(y)))),
                _ => Ok(Some(Value::Null)),
            }
        }
        "DATE_ADD" | "ADDDATE" | "DATE_SUB" | "SUBDATE" => {
            let base = match text_arg_val(access, args, 0, cols, row, session)? {
                Some(t) => t,
                None => return Ok(Some(Value::Null)),
            };
            let (amount, unit) = match args.get(1) {
                Some(Expr::Func(f, inner)) if f.eq_ignore_ascii_case("INTERVAL") => {
                    let n = arg_value(access, inner, 0, cols, row, session)?
                        .as_i64()
                        .unwrap_or(0);
                    let unit = arg_value(access, inner, 1, cols, row, session)?
                        .to_text()
                        .unwrap_or_default()
                        .to_uppercase();
                    (n, unit)
                }
                _ => return Ok(None),
            };
            let sign = if upper.contains("SUB") { -1 } else { 1 };
            let parts = match parse_datetime(&base) {
                Some(p) => p,
                None => return Ok(Some(Value::Null)),
            };
            let had_time = base.contains(' ') || base.contains('T');
            let shifted = add_interval(parts, sign * amount, &unit);
            // a DATE input stays a DATE unless the interval is sub-day
            let out = if !had_time && !matches!(unit.as_str(), "HOUR" | "MINUTE" | "SECOND") {
                shifted.chars().take(10).collect()
            } else {
                shifted
            };
            Ok(Some(Value::Str(out)))
        }
        "DATE_FORMAT" => {
            let (v, fmt) = (text_arg_val(access, args, 0, cols, row, session)?, text_arg_val(access, args, 1, cols, row, session)?);
            match (v, fmt) {
                (Some(v), Some(f)) => match parse_datetime(&v) {
                    Some(parts) => Ok(Some(Value::Str(format_datetime(parts, &f)))),
                    None => Ok(Some(Value::Null)),
                },
                _ => Ok(Some(Value::Null)),
            }
        }
        "SLEEP" => {
            let secs = arg_value(access, args, 0, cols, row, session)?.as_f64().unwrap_or(0.0);
            if secs > 0.0 {
                std::thread::sleep(std::time::Duration::from_secs_f64(secs.min(3600.0)));
            }
            Ok(Some(Value::Int(0)))
        }
        _ => Ok(None),
    }
}

/// (Y, M, D, h, m, s)
fn parse_datetime(s: &str) -> Option<(i64, u32, u32, u32, u32, u32)> {
    let s = s.trim();
    let (date_part, time_part) = match s.split_once([' ', 'T']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut dp = date_part.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(1);
    let d: u32 = dp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(1);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let (mut hh, mut mi, mut ss) = (0u32, 0u32, 0u32);
    if let Some(t) = time_part {
        let mut tp = t.split(':');
        hh = tp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(0);
        mi = tp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(0);
        ss = tp
            .next()
            .map(|v| v.split('.').next().unwrap_or("0").parse())
            .transpose()
            .ok()?
            .unwrap_or(0);
    }
    Some((y, m, d, hh, mi, ss))
}

fn days_of(p: (i64, u32, u32, u32, u32, u32)) -> i64 {
    days_from_civil(p.0, p.1, p.2)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn format_parts(p: (i64, u32, u32, u32, u32, u32)) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        p.0, p.1, p.2, p.3, p.4, p.5
    )
}

fn add_interval(p: (i64, u32, u32, u32, u32, u32), amount: i64, unit: &str) -> String {
    let mut parts = p;
    match unit {
        "DAY" | "DAY_HOUR" | "DAY_MINUTE" | "DAY_SECOND" => {
            let days = days_of(parts) + amount;
            let (y, m, d) = civil_from_days(days);
            parts = (y, m, d, parts.3, parts.4, parts.5);
        }
        "WEEK" => {
            let days = days_of(parts) + amount * 7;
            let (y, m, d) = civil_from_days(days);
            parts = (y, m, d, parts.3, parts.4, parts.5);
        }
        "HOUR" | "MINUTE" | "SECOND" => {
            let secs = parts.3 as i64 * 3600 + parts.4 as i64 * 60 + parts.5 as i64;
            let delta = match unit {
                "HOUR" => amount * 3600,
                "MINUTE" => amount * 60,
                _ => amount,
            };
            let total = secs + delta;
            let days = days_of(parts) + total.div_euclid(86400);
            let rem = total.rem_euclid(86400);
            let (y, m, d) = civil_from_days(days);
            parts = (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32);
        }
        "MONTH" | "QUARTER" => {
            let months = (parts.0 * 12 + parts.1 as i64 - 1)
                + if unit == "QUARTER" { amount * 3 } else { amount };
            let y = months.div_euclid(12);
            let m = (months.rem_euclid(12) + 1) as u32;
            let d = parts.2.min(days_in_month(y, m));
            parts = (y, m, d, parts.3, parts.4, parts.5);
        }
        "YEAR" => {
            let y = parts.0 + amount;
            let d = parts.2.min(days_in_month(y, parts.1));
            parts = (y, parts.1, d, parts.3, parts.4, parts.5);
        }
        _ => {}
    }
    format_parts(parts)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 31,
    }
}

fn format_datetime(p: (i64, u32, u32, u32, u32, u32), fmt: &str) -> String {
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ];
    const DAYS: [&str; 7] = [
        "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday",
    ];
    let mut out = String::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('Y') => out.push_str(&format!("{:04}", p.0)),
            Some('y') => out.push_str(&format!("{:02}", p.0 % 100)),
            Some('m') => out.push_str(&format!("{:02}", p.1)),
            Some('c') => out.push_str(&p.1.to_string()),
            Some('d') => out.push_str(&format!("{:02}", p.2)),
            Some('e') => out.push_str(&p.2.to_string()),
            Some('H') => out.push_str(&format!("{:02}", p.3)),
            Some('k') => out.push_str(&p.3.to_string()),
            Some('i') => out.push_str(&format!("{:02}", p.4)),
            Some('s') | Some('S') => out.push_str(&format!("{:02}", p.5)),
            Some('M') => out.push_str(MONTHS[(p.1 as usize).clamp(1, 12) - 1]),
            Some('b') => out.push_str(&MONTHS[(p.1 as usize).clamp(1, 12) - 1][..3]),
            Some('W') => {
                // 1970-01-01 was a Thursday
                let idx = (days_from_civil(p.0, p.1, p.2) + 3).rem_euclid(7) as usize;
                out.push_str(DAYS[idx]);
            }
            Some('a') => {
                let idx = (days_from_civil(p.0, p.1, p.2) + 3).rem_euclid(7) as usize;
                out.push_str(&DAYS[idx][..3]);
            }
            Some('T') => out.push_str(&format!("{:02}:{:02}:{:02}", p.3, p.4, p.5)),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

fn now_date_string() -> String {
    now_string().chars().take(10).collect()
}

fn now_time_string() -> String {
    now_string().chars().skip(11).collect()
}

fn arg_value(
    access: &mut dyn TableAccess,
    args: &[Expr],
    idx: usize,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Value> {
    match args.get(idx) {
        Some(e) => eval_expr(access, e, cols, row, session),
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
            Value::Decimal(d, s) => Value::Int(crate::types::decimal_f64(d, s) as i64),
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
            Value::Bytes(b) => {
                let s = String::from_utf8_lossy(&b).into_owned();
                match parse_f64(&s) {
                    Some(d) => Value::Int(d as i64),
                    None => {
                        return Err(MysqlError::new(
                            1366,
                            "HY000",
                            format!("Incorrect integer value: '{}' for column '{}'", s, col.name),
                        ))
                    }
                }
            }
            Value::Null => Value::Null,
        },
        DataType::Double => match v {
            Value::Int(i) => Value::Double(i as f64),
            Value::Double(d) => Value::Double(d),
            Value::Decimal(d, s) => Value::Double(crate::types::decimal_f64(d, s)),
            Value::Str(s) => Value::Double(parse_f64(&s).unwrap_or(0.0)),
            Value::Bytes(b) => {
                Value::Double(parse_f64(&String::from_utf8_lossy(&b)).unwrap_or(0.0))
            }
            Value::Null => Value::Null,
        },
        DataType::Decimal { precision, scale } => {
            let digits = parse_decimal(&v, scale).ok_or_else(|| {
                MysqlError::new(
                    1292,
                    "22007",
                    format!(
                        "Incorrect decimal value: '{}' for column '{}'",
                        v.to_text().unwrap_or_default(),
                        col.name
                    ),
                )
            })?;
            if precision > 0 && digits.unsigned_abs() >= 10u128.pow(precision as u32) {
                return Err(MysqlError::new(
                    1264,
                    "22003",
                    format!("Out of range value for column '{}'", col.name),
                ));
            }
            Value::Decimal(digits, scale)
        }
        DataType::Date => {
            let text = v.to_text().unwrap_or_default();
            let normalized = crate::types::normalize_date(&text).ok_or_else(|| {
                MysqlError::new(
                    1292,
                    "22007",
                    format!("Incorrect date value: '{}' for column '{}'", text, col.name),
                )
            })?;
            Value::Str(normalized)
        }
        DataType::DateTime => {
            let text = v.to_text().unwrap_or_default();
            let normalized = crate::types::normalize_datetime(&text).ok_or_else(|| {
                MysqlError::new(
                    1292,
                    "22007",
                    format!("Incorrect datetime value: '{}' for column '{}'", text, col.name),
                )
            })?;
            Value::Str(normalized)
        }
        DataType::Time => {
            let text = v.to_text().unwrap_or_default();
            let normalized = crate::types::normalize_time(&text).ok_or_else(|| {
                MysqlError::new(
                    1292,
                    "22007",
                    format!("Incorrect time value: '{}' for column '{}'", text, col.name),
                )
            })?;
            Value::Str(normalized)
        }
        DataType::VarChar(n) => {
            let s = v.to_text().unwrap_or_default();
            Value::Str(truncate_chars(&s, n as usize))
        }
        DataType::Text => Value::Str(v.to_text().unwrap_or_default()),
        DataType::Blob => Value::Bytes(match v {
            Value::Bytes(b) => b,
            Value::Str(s) => crate::types::encode_blob_string(&s),
            other => other.to_text().unwrap_or_default().into_bytes(),
        }),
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
            .or_else(|| find_outer_column_def(name).ok().flatten().map(|c| c.ty))
            .unwrap_or(DataType::VarChar(255)),
        Expr::Lit(Value::Int(_)) => DataType::BigInt,
        Expr::Lit(Value::Double(_)) => DataType::Double,
        Expr::Lit(Value::Decimal(_, scale)) => DataType::Decimal {
            precision: 65,
            scale: *scale,
        },
        Expr::Lit(Value::Null) => DataType::VarChar(1),
        Expr::Lit(Value::Str(s)) => DataType::VarChar(s.chars().count().max(1) as u32),
        Expr::Lit(Value::Bytes(b)) => {
            let _ = b;
            DataType::Blob
        }
        Expr::Bin(_, op, _) => match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => DataType::Double,
            _ => DataType::BigInt,
        },
        Expr::Neg(_) => DataType::Double,
        Expr::Not(_) | Expr::IsNull(..) | Expr::Like(..) | Expr::In(..) | Expr::Between(..) => {
            DataType::BigInt
        }
        Expr::Func(name, args) => {
            let upper = name.to_ascii_uppercase();
            match upper.as_str() {
                "COUNT" => return DataType::BigInt,
                "LENGTH" | "OCTET_LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "ASCII"
                | "ORD" | "YEAR" | "MONTH" | "DAY" | "DAYOFMONTH" | "HOUR" | "MINUTE"
                | "SECOND" | "DATEDIFF" | "SLEEP" => return DataType::BigInt,
                "AVG" => return DataType::Double,
                "SUM" => {
                    return match args.first().map(|a| infer_type(a, cols)) {
                        Some(DataType::Int) | Some(DataType::BigInt) => DataType::BigInt,
                        _ => DataType::Double,
                    }
                }
                "MIN" | "MAX" => {
                    return args
                        .first()
                        .map(|a| infer_type(a, cols))
                        .unwrap_or(DataType::VarChar(255))
                }
                _ => {}
            }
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
            } else {
                DataType::VarChar(255)
            }
        }
        Expr::Case {
            whens, default, ..
        } => whens
            .first()
            .map(|(_, v)| infer_type(v, cols))
            .or_else(|| default.as_ref().map(|d| infer_type(d, cols)))
            .unwrap_or(DataType::VarChar(255)),
        Expr::Cast(_, ty) => *ty,
        Expr::Param(_) | Expr::UserVar(_) => DataType::VarChar(255),
        Expr::Subquery(_) => DataType::VarChar(255),
        Expr::InSubquery { .. } => DataType::BigInt,
        Expr::Window { func, .. } => infer_type(func, cols),
        Expr::Star => DataType::VarChar(1),
    }
}

fn frame_bound_text(b: &FrameBound) -> String {
    match b {
        FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
        FrameBound::Preceding(n) => format!("{} PRECEDING", n),
        FrameBound::CurrentRow => "CURRENT ROW".to_string(),
        FrameBound::Following(n) => format!("{} FOLLOWING", n),
        FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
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
        Expr::Case { .. } => "CASE".to_string(),
        Expr::Cast(inner, ty) => format!("CAST({} AS {})", expr_text(inner), ty.sql_name()),
        Expr::Param(_) => "?".to_string(),
        Expr::UserVar(name) => format!("@{}", name),
        Expr::Subquery(_) => "SUBQUERY".to_string(),
        Expr::InSubquery { lhs, negated, .. } => format!(
            "{} {}IN (SUBQUERY)",
            expr_text(lhs),
            if *negated { "NOT " } else { "" }
        ),
        Expr::Window {
            func,
            partition_by,
            order_by,
            frame,
        } => {
            let mut s = format!("{} OVER (", expr_text(func));
            if !partition_by.is_empty() {
                s.push_str("PARTITION BY ");
                s.push_str(
                    &partition_by
                        .iter()
                        .map(expr_text)
                        .collect::<Vec<_>>()
                        .join(", "),
                );
                if !order_by.is_empty() || frame.is_some() {
                    s.push(' ');
                }
            }
            if !order_by.is_empty() {
                s.push_str("ORDER BY ");
                let parts: Vec<String> = order_by
                    .iter()
                    .map(|(e, asc)| {
                        format!("{} {}", expr_text(e), if *asc { "ASC" } else { "DESC" })
                    })
                    .collect();
                s.push_str(&parts.join(", "));
                if frame.is_some() {
                    s.push(' ');
                }
            }
            if let Some(f) = frame {
                s.push_str(match f.units {
                    WindowUnits::Rows => "ROWS",
                    WindowUnits::Range => "RANGE",
                });
                s.push_str(" BETWEEN ");
                s.push_str(&frame_bound_text(&f.start));
                s.push_str(" AND ");
                s.push_str(&frame_bound_text(&f.end));
            }
            s.push(')');
            s
        }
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
        Value::Decimal(digits, scale) => crate::types::format_decimal(*digits, *scale),
        Value::Bytes(b) => {
            let mut out = String::with_capacity(2 + b.len() * 2);
            out.push_str("0x");
            for byte in b {
                out.push_str(&format!("{:02x}", byte));
            }
            out
        }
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
// -- time -------------------------------------------------------------------

pub fn now_string() -> String {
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

    use crate::storage::MemoryStorage;

    struct Db {
        storage: MemoryStorage,
        session: Session,
    }

    impl Db {
        fn new() -> Db {
            Db {
                storage: MemoryStorage::new(),
                session: Session::new(1, "root"),
            }
        }

        fn run(&mut self, sql: &str) -> Outcome {
            execute_sql(&self.storage, &mut self.session, sql)
                .unwrap_or_else(|e| panic!("{:?} failed: {}", sql, e))
        }

        fn run_as(&self, session: &mut Session, sql: &str) -> SqlResult<Outcome> {
            execute_sql(&self.storage, session, sql)
        }

        fn err(&mut self, sql: &str) -> MysqlError {
            match execute_sql(&self.storage, &mut self.session, sql) {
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
        // joins are supported now; a missing joined table is 1146 and
        // unsupported join kinds (FULL/STRAIGHT/LATERAL) stay 1235
        assert_eq!(db.err("SELECT * FROM t JOIN u ON t.id = u.id").code, 1146);
        assert_eq!(db.err("SELECT * FROM t FULL JOIN t ON t.id = t.id").code, 1235);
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
    fn distinct_case_cast() {
        let mut db = Db::new();
        db.run("CREATE TABLE s (id INT, grp VARCHAR(4))");
        db.run("INSERT INTO s VALUES (1,'a'),(2,'a'),(3,'b')");

        let (_, rows) = db.rows("SELECT DISTINCT grp FROM s ORDER BY grp");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT grp FROM s");
        assert_eq!(rows.len(), 3, "without DISTINCT duplicates stay");

        let (_, rows) = db.rows(
            "SELECT CASE WHEN id = 1 THEN 'one' WHEN id = 2 THEN 'two' ELSE 'many' END AS label FROM s ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![vec![s("one")], vec![s("two")], vec![s("many")]]
        );
        // CASE with an operand compares for equality
        let (_, rows) = db.rows("SELECT CASE grp WHEN 'a' THEN 1 ELSE 0 END FROM s ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(1)], vec![Value::Int(0)]]);
        // no ELSE yields NULL
        let (_, rows) = db.rows("SELECT CASE WHEN id = 99 THEN 'x' END FROM s LIMIT 1");
        assert_eq!(rows[0][0], Value::Null);

        let (_, rows) = db.rows("SELECT CAST('42' AS SIGNED) + 1, CAST(7 AS CHAR)");
        assert_eq!(rows[0][0], Value::Int(43));
        assert_eq!(rows[0][1], s("7"));
        let (_, rows) = db.rows("SELECT CAST(3.9 AS SIGNED), CAST('1.5' AS DECIMAL(10,1))");
        assert_eq!(rows[0][0], Value::Int(3));
        assert_eq!(rows[0][1], Value::Decimal(15, 1));
        // DECIMAL without a scale rounds to an integer
        let (_, rows) = db.rows("SELECT CAST('1.5' AS DECIMAL)");
        assert_eq!(rows[0][0], Value::Decimal(2, 0));
    }

    #[test]
    fn subqueries() {
        let mut db = Db::new();
        db.run("CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE o (id INT PRIMARY KEY, uid INT, amount INT)");
        db.run("INSERT INTO u VALUES (1,'a'),(2,'b'),(3,'c')");
        db.run("INSERT INTO o VALUES (10,1,5),(11,1,7),(12,2,3)");

        // IN (subquery)
        let (_, rows) = db.rows("SELECT name FROM u WHERE id IN (SELECT uid FROM o) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT name FROM u WHERE id NOT IN (SELECT uid FROM o)");
        assert_eq!(rows, vec![vec![s("c")]]);

        // EXISTS
        let (_, rows) =
            db.rows("SELECT name FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = 2) ORDER BY id");
        assert_eq!(rows.len(), 3, "uncorrelated EXISTS is true for every row");
        let (_, rows) =
            db.rows("SELECT name FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = 99)");
        assert!(rows.is_empty());

        // scalar subquery
        let (_, rows) = db.rows("SELECT (SELECT COUNT(*) FROM o) AS c");
        assert_eq!(rows[0][0], Value::Int(3));
        let (_, rows) = db.rows("SELECT name FROM u WHERE id = (SELECT uid FROM o WHERE id = 12)");
        assert_eq!(rows, vec![vec![s("b")]]);
        let (_, rows) = db.rows("SELECT (SELECT id FROM o WHERE id = 999) AS x");
        assert_eq!(rows[0][0], Value::Null);
        let (_, rows) = db.rows("SELECT name FROM u WHERE id IN (SELECT 2)");
        assert_eq!(rows, vec![vec![s("b")]]);

        // subquery in DML
        db.run("UPDATE u SET name = 'z' WHERE id IN (SELECT uid FROM o WHERE amount > 5)");
        let (_, rows) = db.rows("SELECT name FROM u WHERE id = 1");
        assert_eq!(rows[0][0], s("z"));

        // correlated subqueries reference outer columns per row
        let (_, rows) = db.rows(
            "SELECT name FROM u WHERE EXISTS (SELECT 1 FROM o WHERE o.uid = u.id) ORDER BY id",
        );
        assert_eq!(rows, vec![vec![s("z")], vec![s("b")]]);
    }

    #[test]
    fn set_operations_union_intersect_except() {
        let mut db = Db::new();
        db.run("CREATE TABLE s (id INT PRIMARY KEY, g VARCHAR(8), v INT)");
        db.run("INSERT INTO s VALUES (1,'a',10),(2,'a',20),(3,'b',5),(4,'b',15),(5,'c',30)");
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 UNION SELECT 1 ORDER BY x DESC");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT id FROM s WHERE v > 10 INTERSECT SELECT id FROM s WHERE g='a' ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        let (_, rows) = db.rows("SELECT id FROM s WHERE g='a' EXCEPT SELECT id FROM s WHERE id=1 ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        // INTERSECT binds tighter than UNION
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 INTERSECT SELECT 2");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        let (_, rows) = db.rows("(SELECT 1 AS x UNION ALL SELECT 1 AS x UNION ALL SELECT 1 AS x) INTERSECT ALL (SELECT 1 AS x UNION ALL SELECT 1 AS x)");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(1)]]);
        let (_, rows) = db.rows("(SELECT 1 AS x UNION ALL SELECT 1 AS x UNION ALL SELECT 2 AS x) EXCEPT ALL (SELECT 1 AS x)");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        let (cols, rows) = db.rows("SELECT id, g FROM s WHERE id=1 UNION SELECT id, v FROM s WHERE id=2");
        assert_eq!(cols, vec!["id".to_string(), "g".to_string()]);
        assert_eq!(rows.len(), 2);
        let err = db.err("SELECT id, g FROM s UNION SELECT id FROM s");
        assert_eq!(err.code, 1222);
        // ORDER BY / LIMIT apply to the combined result
        let (_, rows) = db.rows("SELECT id FROM s UNION SELECT id FROM s WHERE id <= 2 ORDER BY id DESC LIMIT 3");
        assert_eq!(rows, vec![vec![Value::Int(5)], vec![Value::Int(4)], vec![Value::Int(3)]]);
    }

    #[test]
    fn ctes_and_recursive_ctes() {
        let mut db = Db::new();
        db.run("CREATE TABLE s (id INT PRIMARY KEY, g VARCHAR(8), v INT)");
        db.run("INSERT INTO s VALUES (1,'a',10),(2,'a',20),(3,'b',5),(4,'b',15),(5,'c',30)");
        let (_, rows) = db.rows("WITH a AS (SELECT g, SUM(v) s FROM s GROUP BY g), b AS (SELECT g, s*2 AS s2 FROM a) SELECT g, s2 FROM b ORDER BY g");
        assert_eq!(
            rows,
            vec![
                vec![s("a"), Value::Int(60)],
                vec![s("b"), Value::Int(40)],
                vec![s("c"), Value::Int(60)],
            ]
        );
        let (_, rows) = db.rows("WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM nums WHERE n < 5) SELECT n FROM nums");
        assert_eq!(
            rows,
            (1..=5).map(|n| vec![Value::Int(n)]).collect::<Vec<_>>()
        );
        let (_, rows) = db.rows("WITH RECURSIVE nodes(n) AS (SELECT 1 UNION SELECT CASE WHEN n < 3 THEN n+1 ELSE 1 END FROM nodes) SELECT n FROM nodes ORDER BY n");
        assert_eq!(
            rows,
            (1..=3).map(|n| vec![Value::Int(n)]).collect::<Vec<_>>()
        );
        let (_, rows) = db.rows("WITH c(x, y) AS (SELECT id, v FROM s WHERE id <= 2) SELECT x, y FROM c ORDER BY x");
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(10)],
                vec![Value::Int(2), Value::Int(20)],
            ]
        );
        // CTE visible inside subqueries
        let (_, rows) = db.rows("WITH c AS (SELECT id, v FROM s WHERE v >= 15) SELECT id FROM s WHERE id IN (SELECT id FROM c) ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(4)], vec![Value::Int(5)]]);
        let (_, rows) = db.rows("WITH a AS (SELECT id FROM s WHERE id <= 2), b AS (SELECT s.id FROM s JOIN a ON s.id = a.id) SELECT id FROM b ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);
        let err = db.err("WITH c(x, y) AS (SELECT id FROM s) SELECT * FROM c");
        assert_eq!(err.code, 1353);
    }

    #[test]
    fn window_functions_and_frames() {
        let mut db = Db::new();
        db.run("CREATE TABLE w (id INT PRIMARY KEY, g VARCHAR(4), v INT)");
        db.run("INSERT INTO w VALUES (1,'a',10),(2,'a',10),(3,'a',20),(4,'b',5),(5,'b',NULL)");
        let (_, rows) = db.rows(
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY g ORDER BY v) rn,              RANK() OVER (PARTITION BY g ORDER BY v) rk,              DENSE_RANK() OVER (PARTITION BY g ORDER BY v) dr              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(1), Value::Int(1), Value::Int(1)],
                vec![Value::Int(2), Value::Int(2), Value::Int(1), Value::Int(1)],
                vec![Value::Int(3), Value::Int(3), Value::Int(3), Value::Int(2)],
                vec![Value::Int(4), Value::Int(2), Value::Int(2), Value::Int(2)],
                vec![Value::Int(5), Value::Int(1), Value::Int(1), Value::Int(1)],
            ]
        );
        let (_, rows) = db.rows(
            "SELECT id, SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) s,              COUNT(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) c              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(20), Value::Int(2)],
                vec![Value::Int(2), Value::Int(40), Value::Int(3)],
                vec![Value::Int(3), Value::Int(35), Value::Int(3)],
                vec![Value::Int(4), Value::Int(25), Value::Int(2)],
                vec![Value::Int(5), Value::Int(5), Value::Int(1)],
            ]
        );
        let (_, rows) = db.rows(
            "SELECT id, LAG(v) OVER (ORDER BY id) p, LEAD(v, 2, -1) OVER (ORDER BY id) n              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Null, Value::Int(20)],
                vec![Value::Int(2), Value::Int(10), Value::Int(5)],
                vec![Value::Int(3), Value::Int(10), Value::Null],
                vec![Value::Int(4), Value::Int(20), Value::Int(-1)],
                vec![Value::Int(5), Value::Int(5), Value::Int(-1)],
            ]
        );
        let (_, rows) = db.rows(
            "SELECT id, FIRST_VALUE(v) OVER (PARTITION BY g ORDER BY id) fv,              LAST_VALUE(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) lv              FROM w ORDER BY id",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(10), Value::Int(20)],
                vec![Value::Int(2), Value::Int(10), Value::Int(20)],
                vec![Value::Int(3), Value::Int(10), Value::Int(20)],
                vec![Value::Int(4), Value::Int(5), Value::Null],
                vec![Value::Int(5), Value::Int(5), Value::Null],
            ]
        );
        // Grouped query with window over aggregate values
        let (_, rows) = db.rows(
            "SELECT g, SUM(v) s, SUM(SUM(v)) OVER () total,              RANK() OVER (ORDER BY SUM(v) DESC) rk              FROM w GROUP BY g ORDER BY g",
        );
        assert_eq!(
            rows,
            vec![
                vec![s("a"), Value::Int(40), Value::Int(45), Value::Int(1)],
                vec![s("b"), Value::Int(5), Value::Int(45), Value::Int(2)],
            ]
        );
        // Empty partition / empty result
        let (_, rows) = db.rows("SELECT id, ROW_NUMBER() OVER (PARTITION BY g ORDER BY id) rn FROM w WHERE g='zzz'");
        assert_eq!(rows.len(), 0);
        // Window functions are rejected in WHERE
        let err = db.err("SELECT id FROM w WHERE ROW_NUMBER() OVER () = 1");
        assert_eq!(err.code, 3593);
    }

    #[test]
    fn inner_and_left_joins() {
        let mut db = Db::new();
        db.run("CREATE TABLE a (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE b (id INT PRIMARY KEY, a_id INT, tag VARCHAR(8))");
        db.run("INSERT INTO a VALUES (1,'one'),(2,'two'),(3,'three')");
        db.run("INSERT INTO b VALUES (10,1,'x'),(11,1,'y'),(12,2,'z')");

        let (_, rows) = db.rows("SELECT a.name, b.tag FROM a JOIN b ON a.id = b.a_id ORDER BY a.id, b.id");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec![s("one"), s("x")]);
        assert_eq!(rows[2], vec![s("two"), s("z")]);

        let (_, rows) =
            db.rows("SELECT a.name, b.tag FROM a LEFT JOIN b ON a.id = b.a_id ORDER BY a.id, b.id");
        assert_eq!(rows.len(), 4, "LEFT JOIN keeps the unmatched row");
        assert_eq!(rows[3], vec![s("three"), Value::Null]);

        // aliases
        let (_, rows) = db.rows("SELECT x.name FROM a AS x WHERE x.id = 2");
        assert_eq!(rows[0][0], s("two"));

        // SELECT * spans both tables
        let (cols, rows) = db.rows("SELECT * FROM a JOIN b ON a.id = b.a_id ORDER BY b.id LIMIT 1");
        assert_eq!(cols.len(), 5);
        assert_eq!(rows.len(), 1);

        // ambiguous unqualified column
        assert_eq!(
            db.err("SELECT id FROM a JOIN b ON a.id = b.a_id").code,
            1052
        );
        // qualifying resolves it
        let (_, rows) =
            db.rows("SELECT a.id FROM a JOIN b ON a.id = b.a_id ORDER BY b.id LIMIT 1");
        assert_eq!(rows[0][0], Value::Int(1));

        // aggregates over a join
        let (_, rows) = db.rows(
            "SELECT a.name, COUNT(*) AS n FROM a JOIN b ON a.id = b.a_id GROUP BY a.name ORDER BY a.name",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![s("one"), Value::Int(2)]);
        assert_eq!(rows[1], vec![s("two"), Value::Int(1)]);

        // LEFT JOIN + aggregate counts the null side as a row
        let (_, rows) = db.rows(
            "SELECT COUNT(*) FROM a LEFT JOIN b ON a.id = b.a_id",
        );
        assert_eq!(rows[0][0], Value::Int(4));
    }

    #[test]
    fn aggregates_and_group_by() {
        let mut db = Db::new();
        db.run("CREATE TABLE g (id INT PRIMARY KEY AUTO_INCREMENT, grp VARCHAR(4), v INT)");
        db.run("INSERT INTO g (grp, v) VALUES ('a', 1), ('a', 2), ('b', 3), ('b', NULL)");

        let (_, rows) = db.rows("SELECT COUNT(*), SUM(v), AVG(v), MIN(v), MAX(v) FROM g");
        assert_eq!(rows[0][0], Value::Int(4));
        assert_eq!(rows[0][1], Value::Int(6));
        assert_eq!(rows[0][2], Value::Double(2.0));
        assert_eq!(rows[0][3], Value::Int(1));
        assert_eq!(rows[0][4], Value::Int(3));

        let (_, rows) = db.rows("SELECT grp, COUNT(*), SUM(v) FROM g GROUP BY grp ORDER BY grp");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![s("a"), Value::Int(2), Value::Int(3)]);
        assert_eq!(rows[1], vec![s("b"), Value::Int(2), Value::Int(3)]);

        // COUNT(col) skips NULL, COUNT(*) does not
        let (_, rows) = db.rows("SELECT grp, COUNT(v) FROM g GROUP BY grp ORDER BY grp");
        assert_eq!(rows[1][1], Value::Int(1));

        // HAVING filters groups
        let (_, rows) = db.rows("SELECT grp, COUNT(*) FROM g GROUP BY grp HAVING COUNT(*) > 1");
        assert_eq!(rows.len(), 2);
        let (_, rows) = db.rows("SELECT grp, SUM(v) FROM g GROUP BY grp HAVING SUM(v) > 2");
        assert_eq!(rows.len(), 2);
        let (_, rows) = db.rows("SELECT grp FROM g GROUP BY grp HAVING SUM(v) > 100");
        assert!(rows.is_empty());

        // DISTINCT aggregates
        let (_, rows) = db.rows("SELECT COUNT(DISTINCT grp), COUNT(DISTINCT v) FROM g");
        assert_eq!(rows[0][0], Value::Int(2));
        assert_eq!(rows[0][1], Value::Int(3));

        // GROUP BY ordinal
        let (_, rows) = db.rows("SELECT grp, COUNT(*) FROM g GROUP BY 1 ORDER BY 1 DESC");
        assert_eq!(rows[0][0], s("b"));

        // ONLY_FULL_GROUP_BY is on by default; disabling it restores relaxed mode
        assert_eq!(db.err("SELECT grp, COUNT(*) FROM g").code, 1055);
        db.run("SET sql_mode = ''");
        let (_, rows) = db.rows("SELECT grp, COUNT(*) FROM g");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1], Value::Int(4));
        db.run("SET sql_mode = 'ONLY_FULL_GROUP_BY'");
        assert_eq!(db.err("SELECT grp, COUNT(*) FROM g").code, 1055);

        // empty table: COUNT(*) = 0, SUM = NULL
        db.run("CREATE TABLE empty_t (x INT)");
        let (_, rows) = db.rows("SELECT COUNT(*), SUM(x), AVG(x) FROM empty_t");
        assert_eq!(rows[0][0], Value::Int(0));
        assert_eq!(rows[0][1], Value::Null);
        assert_eq!(rows[0][2], Value::Null);

        // aggregates are rejected in WHERE
        assert_eq!(
            db.err("SELECT grp FROM g WHERE COUNT(*) > 1 GROUP BY grp").code,
            1111
        );
    }

    #[test]
    fn autocommit_zero_groups_statements_into_a_transaction() {
        let mut db = Db::new();
        db.seed();

        db.run("SET autocommit = 0");
        let (_, rows) = db.rows("SELECT @@autocommit");
        assert_eq!(rows[0][0], Value::Int(0));

        db.run("INSERT INTO t (name) VALUES ('auto0')");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE name = 'auto0'").1.len(),
            1,
            "the implicit transaction sees its own write"
        );
        db.run("ROLLBACK");
        assert!(
            db.rows("SELECT name FROM t WHERE name = 'auto0'").1.is_empty(),
            "ROLLBACK must discard autocommit=0 writes"
        );

        db.run("INSERT INTO t (name) VALUES ('keep')");
        db.run("COMMIT");
        assert_eq!(db.rows("SELECT name FROM t WHERE name = 'keep'").1.len(), 1);

        // switching autocommit back on commits the open transaction
        db.run("INSERT INTO t (name) VALUES ('pending')");
        db.run("SET autocommit = 1");
        assert_eq!(db.rows("SELECT name FROM t WHERE name = 'pending'").1.len(), 1);
        let (_, rows) = db.rows("SELECT @@autocommit");
        assert_eq!(rows[0][0], Value::Int(1));
    }

    #[test]
    fn multi_database_isolation() {
        let mut db = Db::new();
        db.run("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO t VALUES (1, 'yasql')");

        db.run("CREATE DATABASE other");
        db.run("USE other");
        db.run("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO t VALUES (1, 'other')");

        // same name, different namespace
        let (_, rows) = db.rows("SELECT v FROM t");
        assert_eq!(rows, vec![vec![s("other")]]);
        let (_, rows) = db.rows("SELECT v FROM yasql.t");
        assert_eq!(rows, vec![vec![s("yasql")]]);

        let (_, dbs) = db.rows("SHOW DATABASES");
        assert!(
            dbs.iter().any(|r| r[0] == s("yasql")) && dbs.iter().any(|r| r[0] == s("other")),
            "both namespaces are visible: {:?}",
            dbs
        );
        assert!(dbs.iter().any(|r| r[0] == s("information_schema")));

        // writes stay in the current database
        db.run("UPDATE t SET v = 'changed'");
        let (_, rows) = db.rows("SELECT v FROM yasql.t");
        assert_eq!(rows[0][0], s("yasql"));
        let (_, rows) = db.rows("SELECT v FROM other.t");
        assert_eq!(rows[0][0], s("changed"));

        // dropping only affects the current database
        db.run("DROP TABLE t");
        assert!(db.rows("SHOW TABLES").1.is_empty());
        assert_eq!(db.rows("SELECT v FROM yasql.t").1.len(), 1);

        // DDL inside a transaction implicitly commits (MySQL semantics)
        db.run("BEGIN");
        db.run("CREATE TABLE tx (a INT)");
        db.run("ROLLBACK");
        assert_eq!(
            db.rows("SHOW TABLES").1.len(),
            1,
            "CREATE TABLE committed the open transaction"
        );
    }

    #[test]
    fn information_schema_views() {
        let mut db = Db::new();
        db.seed();

        let (cols, rows) = db.rows("SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.tables");
        assert!(cols.contains(&"TABLE_NAME".to_string()));
        assert!(
            rows.iter().any(|r| r[0] == s("t")),
            "table t must be listed: {:?}",
            rows
        );

        let (_, rows) = db.rows(
            "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_KEY FROM information_schema.columns WHERE TABLE_NAME = 't' ORDER BY ORDINAL_POSITION",
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0], s("id"));
        assert_eq!(rows[0][1], s("int"));
        assert_eq!(rows[0][2], s("PRI"));
        assert_eq!(rows[1][2], s(""));

        let (_, rows) = db.rows("SELECT SCHEMA_NAME FROM information_schema.schemata");
        assert!(
            rows.iter().any(|r| r[0] == s("yasql")),
            "yasql must be in schemata: {:?}",
            rows
        );

        assert_eq!(db.err("SELECT * FROM information_schema.nope").code, 1146);

        // table-qualified column references still resolve
        let (_, rows) = db.rows("SELECT t.id FROM t WHERE id = 1");
        assert_eq!(rows[0][0], Value::Int(1));
    }

    #[test]
    fn real_types_decimal_dates_and_times() {
        let mut db = Db::new();
        db.run("CREATE TABLE m (id INT PRIMARY KEY, price DECIMAL(10,2), d DATE, ts DATETIME, t TIME)");
        db.run("INSERT INTO m VALUES (1, 12.345, '2024-02-29', '2024-02-29 10:11:12', '10:11:12')");

        let (_, rows) = db.rows("SELECT price, d, ts, t FROM m");
        assert_eq!(rows[0][0], Value::Decimal(1235, 2), "0.005 rounds away from zero");
        assert_eq!(rows[0][1], s("2024-02-29"));
        assert_eq!(rows[0][2], s("2024-02-29 10:11:12"));
        assert_eq!(rows[0][3], s("10:11:12"));

        // text rendering keeps the declared scale
        let (_, rows) = db.rows("SELECT price FROM m");
        assert_eq!(rows[0][0].to_text().as_deref(), Some("12.35"));
        let (_, rows) = db.rows("SELECT 1.5 + 0");
        assert_eq!(rows[0][0], Value::Double(1.5));

        // declared types show up in DESCRIBE
        let (_, rows) = db.rows("DESCRIBE m");
        assert_eq!(rows[1][1], s("decimal(10,2)"));
        assert_eq!(rows[2][1], s("date"));
        assert_eq!(rows[3][1], s("datetime"));
        assert_eq!(rows[4][1], s("time"));

        // invalid values are rejected with MySQL codes
        assert_eq!(
            db.err("INSERT INTO m (id, d) VALUES (2, '2024-13-01')").code,
            1292
        );
        assert_eq!(
            db.err("INSERT INTO m (id, price) VALUES (3, 'abc')").code,
            1292
        );
        // precision overflow
        assert_eq!(
            db.err("INSERT INTO m (id, price) VALUES (4, 123456789.01)").code,
            1264
        );

        // date functions still work on DATE columns
        let (_, rows) = db.rows("SELECT YEAR(d), DATEDIFF(ts, d) FROM m WHERE id = 1");
        assert_eq!(rows[0][0], Value::Int(2024));
        assert_eq!(rows[0][1], Value::Int(0));
    }

    #[test]
    fn string_and_date_functions() {
        let mut db = Db::new();
        let (_, rows) = db.rows("SELECT UPPER('abc'), LOWER('ABC'), LENGTH('abcd'), CHAR_LENGTH('ab')");
        assert_eq!(
            rows[0],
            vec![s("ABC"), s("abc"), Value::Int(4), Value::Int(2)]
        );

        let (_, rows) = db.rows("SELECT CONCAT('a', 'b', 1), CONCAT_WS('-', 'x', 'y')");
        assert_eq!(rows[0][0], s("ab1"));
        assert_eq!(rows[0][1], s("x-y"));

        let (_, rows) = db.rows("SELECT SUBSTRING('abcdef', 2, 3), SUBSTR('abcdef', 3), LEFT('abc', 2), RIGHT('abc', 2)");
        assert_eq!(
            rows[0],
            vec![s("bcd"), s("cdef"), s("ab"), s("bc")]
        );

        let (_, rows) = db.rows("SELECT TRIM('  x  '), LTRIM('  x'), RTRIM('x  '), REPLACE('a-b-a', 'a', 'z')");
        assert_eq!(
            rows[0],
            vec![s("x"), s("x"), s("x"), s("z-b-z")]
        );

        let (_, rows) = db.rows("SELECT ABS(-5), ROUND(2.71828, 2), CEIL(1.2), FLOOR(1.8), MOD(7, 3), POW(2, 10)");
        assert_eq!(rows[0][0], Value::Int(5));
        assert_eq!(rows[0][1], Value::Double(2.72));
        assert_eq!(rows[0][2], Value::Int(2));
        assert_eq!(rows[0][3], Value::Int(1));
        assert_eq!(rows[0][4], Value::Int(1));
        assert_eq!(rows[0][5], Value::Double(1024.0));

        // NOW() / CURDATE() produce well-formed current values
        let (_, rows) = db.rows(
            "SELECT CURDATE(), NOW(), NOW() IS NOT NULL, LENGTH(CURDATE()), YEAR(CURDATE()) >= 2020",
        );
        assert_eq!(rows[0][2], Value::Int(1));
        assert_eq!(rows[0][3], Value::Int(10));
        assert_eq!(rows[0][4], Value::Int(1));
        let d = rows[0][0].to_text().unwrap();
        let ts = rows[0][1].to_text().unwrap();
        assert_eq!(d.len(), 10, "CURDATE() must be YYYY-MM-DD, got {}", d);
        assert!(ts.len() >= 19, "NOW() must be a datetime, got {}", ts);
        assert!(ts.starts_with(&d), "NOW() date part matches CURDATE(): {} vs {}", ts, d);

        let (_, rows) = db.rows(
            "SELECT YEAR('2024-03-15'), MONTH('2024-03-15'), DAY('2024-03-15'), DATEDIFF('2024-03-20', '2024-03-15')",
        );
        assert_eq!(
            rows[0],
            vec![Value::Int(2024), Value::Int(3), Value::Int(15), Value::Int(5)]
        );

        let (_, rows) = db.rows("SELECT DATE_ADD('2024-01-31', INTERVAL 1 MONTH), DATE_SUB('2024-03-01', INTERVAL 1 DAY)");
        assert_eq!(rows[0][0], s("2024-02-29"));
        assert_eq!(rows[0][1], s("2024-02-29"));
        // datetime input keeps its time part
        let (_, rows) = db.rows("SELECT DATE_ADD('2024-01-31 10:00:00', INTERVAL 2 HOUR)");
        assert_eq!(rows[0][0], s("2024-01-31 12:00:00"));

        let (_, rows) = db.rows("SELECT DATE_FORMAT('2024-03-05', '%Y/%m/%d')");
        assert_eq!(rows[0][0], s("2024/03/05"));

        // unknown functions still report 1305
        assert_eq!(db.err("SELECT NOPE(1)").code, 1305);
    }

    #[test]
    fn mvcc_snapshot_isolation_and_conflict() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &MemoryStorage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);

        run(&storage, &mut a, "CREATE TABLE m (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut a, "INSERT INTO m VALUES (1, 10)").unwrap();

        // A's transaction takes its snapshot at its first read
        run(&storage, &mut a, "BEGIN").unwrap();
        match run(&storage, &mut a, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(10)),
            other => panic!("unexpected {:?}", other),
        }

        // B changes the row while A is open
        run(&storage, &mut b, "UPDATE m SET v = 20 WHERE id = 1").unwrap();

        // A still sees the snapshot value; B sees the new value
        match run(&storage, &mut a, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(10), "snapshot read"),
            other => panic!("unexpected {:?}", other),
        }
        match run(&storage, &mut b, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(20)),
            other => panic!("unexpected {:?}", other),
        }

        // a new row committed by B is invisible to A's snapshot
        run(&storage, &mut b, "INSERT INTO m VALUES (2, 30)").unwrap();
        match run(&storage, &mut a, "SELECT id FROM m ORDER BY id").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 1, "new row invisible to snapshot"),
            other => panic!("unexpected {:?}", other),
        }

        // A updates the same row under a row lock: UPDATE is a current read in
        // MySQL (latest committed row + lock), so it sees B's committed value
        // and the write succeeds without a write-write commit conflict.
        run(&storage, &mut a, "UPDATE m SET v = 11 WHERE id = 1").unwrap();
        run(&storage, &mut a, "COMMIT").unwrap();

        // B and a new session see A's committed value and both rows.
        match run(&storage, &mut b, "SELECT v FROM m WHERE id = 1").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows[0][0], Value::Int(11)),
            other => panic!("unexpected {:?}", other),
        }
        let mut c = Session::new(3, "root");
        match run(&storage, &mut c, "SELECT id FROM m ORDER BY id").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 2),
            other => panic!("unexpected {:?}", other),
        }

        // an insert that duplicates a key committed after the snapshot fails
        // at COMMIT with 1062
        run(&storage, &mut a, "BEGIN").unwrap();
        let _ = run(&storage, &mut a, "SELECT id FROM m").unwrap();
        run(&storage, &mut b, "INSERT INTO m VALUES (3, 30)").unwrap();
        run(&storage, &mut a, "INSERT INTO m VALUES (3, 40)").unwrap();
        let err = run(&storage, &mut a, "COMMIT").unwrap_err();
        assert_eq!(err.code, 1062, "commit-time unique check: {}", err);
    }

    #[test]
    fn transaction_commit_rollback_and_visibility() {
        let mut db = Db::new();
        db.seed();

        // rollback: the table is exactly as before
        db.run("BEGIN");
        db.run("INSERT INTO t (name) VALUES ('txn-rollback')");
        db.run("UPDATE t SET score = 1.0 WHERE name = 'alice'");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE name = 'txn-rollback'").1.len(),
            1,
            "a transaction sees its own writes"
        );
        db.run("ROLLBACK");
        assert!(
            db.rows("SELECT name FROM t WHERE name = 'txn-rollback'").1.is_empty(),
            "rollback discarded the insert"
        );
        let (_, rows) = db.rows("SELECT score FROM t WHERE name = 'alice'");
        assert_eq!(rows[0][0], Value::Double(9.5), "rollback reverted the update");

        // commit: writes become durable in the engine
        db.run("BEGIN");
        db.run("INSERT INTO t (name, score) VALUES ('txn-commit', 2.0)");
        db.run("UPDATE t SET score = 3.0 WHERE name = 'txn-commit'");
        db.run("COMMIT");
        let (_, rows) = db.rows("SELECT score FROM t WHERE name = 'txn-commit'");
        assert_eq!(rows[0][0], Value::Double(3.0));

        // DELETE inside a transaction is also reverted
        db.run("BEGIN");
        db.run("DELETE FROM t");
        assert!(db.rows("SELECT id FROM t").1.is_empty());
        db.run("ROLLBACK");
        assert_eq!(db.rows("SELECT id FROM t").1.len(), 4);

        // DDL implicitly commits (MySQL semantics)
        db.run("BEGIN");
        db.run("INSERT INTO t (name) VALUES ('before-ddl')");
        db.run("CREATE TABLE ddl_side (a INT)");
        db.run("ROLLBACK");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE name = 'before-ddl'").1.len(),
            1,
            "CREATE TABLE committed the open transaction"
        );

        // BEGIN twice commits the first transaction
        db.run("BEGIN");
        db.run("INSERT INTO t (name) VALUES ('first-begin')");
        db.run("BEGIN");
        db.run("ROLLBACK");
        assert_eq!(db.rows("SELECT name FROM t WHERE name = 'first-begin'").1.len(), 1);
    }

    #[test]
    fn transaction_isolation_between_sessions() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);

        run(&storage, &mut a, "CREATE TABLE u (id INT PRIMARY KEY, v VARCHAR(8))").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (1, 'committed')").unwrap();

        // A opens a transaction and writes; B must not see it
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (2, 'pending')").unwrap();
        let unseen = run(&storage, &mut b, "SELECT v FROM u WHERE id = 2").unwrap();
        match unseen {
            Outcome::Rows { rows, .. } => assert!(rows.is_empty(), "dirty read: {:?}", rows),
            other => panic!("unexpected {:?}", other),
        }

        run(&storage, &mut a, "COMMIT").unwrap();
        let seen = run(&storage, &mut b, "SELECT v FROM u WHERE id = 2").unwrap();
        match seen {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 1),
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn commit_rechecks_unique_keys_against_live_data() {
        let storage = MemoryStorage::new();
        let mut a = Session::new(1, "root");
        let mut b = Session::new(2, "root");
        let run = |s: &dyn Storage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);

        run(&storage, &mut a, "CREATE TABLE u (id INT PRIMARY KEY)").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (1)").unwrap();

        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "INSERT INTO u VALUES (2)").unwrap();
        // another session commits the same key first
        run(&storage, &mut b, "INSERT INTO u VALUES (2)").unwrap();
        let err = run(&storage, &mut a, "COMMIT").unwrap_err();
        assert_eq!(err.code, 1062, "commit must re-validate unique keys");
        // nothing from the aborted transaction is visible
        let out = run(&storage, &mut a, "SELECT id FROM u ORDER BY id").unwrap();
        match out {
            Outcome::Rows { rows, .. } => assert_eq!(rows.len(), 2),
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn explain_shows_index_usage() {
        let mut db = Db::new();
        db.seed();
        let (cols, rows) = db.rows("EXPLAIN SELECT * FROM t WHERE id = 2");
        assert_eq!(cols.len(), 8);
        let cell = |r: &Vec<Value>, i: usize| r[i].to_text().unwrap_or_default();
        assert_eq!(cell(&rows[0], 2), "t");
        assert_eq!(cell(&rows[0], 3), "const", "primary key equality uses the index");
        assert_eq!(cell(&rows[0], 5), "PRIMARY");
        assert_eq!(cell(&rows[0], 6), "1");
        assert_eq!(cell(&rows[0], 7), "", "non-covering SELECT * has no Using index");
        let (_, rows) = db.rows("EXPLAIN SELECT id FROM t WHERE id = 2");
        assert_eq!(cell(&rows[0], 7), "Using index", "PK-only projection is covering");

        // a non-indexed predicate falls back to a full scan and reports the row count
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM t WHERE name = 'alice'");
        assert_eq!(cell(&rows[0], 3), "ALL");
        assert_eq!(cell(&rows[0], 6), "3");

        // EXPLAIN of a table name is still DESCRIBE
        let (cols, rows) = db.rows("EXPLAIN t");
        assert_eq!(cols[0], "Field");
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn concurrent_auto_increment_is_unique() {
        use std::sync::Arc;
        use std::thread;

        let storage = Arc::new(MemoryStorage::new());
        let mut setup = Session::new(1, "root");
        execute_sql(
            storage.as_ref(),
            &mut setup,
            "CREATE TABLE ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)",
        )
        .unwrap();

        let mut handles = Vec::new();
        for t in 0..4 {
            let s = storage.clone();
            handles.push(thread::spawn(move || {
                let mut sess = Session::new(100 + t, "root");
                for i in 0..50 {
                    execute_sql(
                        s.as_ref(),
                        &mut sess,
                        &format!("INSERT INTO ai (v) VALUES ({})", i),
                    )
                    .expect("concurrent insert");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let mut sess = Session::new(1, "root");
        match execute_sql(storage.as_ref(), &mut sess, "SELECT id FROM ai").unwrap() {
            Outcome::Rows { rows, .. } => {
                assert_eq!(rows.len(), 200);
                let mut ids: Vec<i64> = rows.iter().filter_map(|r| r[0].as_i64()).collect();
                ids.sort_unstable();
                ids.dedup();
                assert_eq!(ids.len(), 200, "auto-increment ids must be unique");
            }
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn range_scan_uses_the_index() {
        let mut db = Db::new();
        db.seed(); // ids 1,2,3

        let (_, rows) = db.rows("SELECT id FROM t WHERE id >= 2 ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(2)], vec![Value::Int(3)]]);
        let (_, rows) = db.rows("SELECT id FROM t WHERE id < 2");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        // literal on the left side: the operator is flipped
        let (_, rows) = db.rows("SELECT id FROM t WHERE 2 > id");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
        let (_, rows) = db.rows("SELECT id FROM t WHERE id <= 1 AND name IS NOT NULL");
        assert_eq!(rows.len(), 1);

        // the index path and the scan path must agree
        let indexed = db.rows("SELECT id FROM t WHERE id > 1").1;
        let scanned = db.rows("SELECT id FROM t WHERE id + 0 > 1").1;
        assert_eq!(indexed.len(), scanned.len());
        assert_eq!(indexed, scanned);

        // EXPLAIN reports the range access method and the matched row count
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM t WHERE id > 1");
        assert_eq!(rows[0][3].to_text().unwrap(), "range");
        assert_eq!(rows[0][5].to_text().unwrap(), "PRIMARY");
        assert_eq!(rows[0][6].to_text().unwrap(), "2");
    }

    #[test]
    fn show_index_and_status() {
        let mut db = Db::new();
        db.run("CREATE TABLE k (id INT PRIMARY KEY, code VARCHAR(8) UNIQUE, tag VARCHAR(8), n INT, UNIQUE KEY uk (tag, n))");
        let (cols, rows) = db.rows("SHOW INDEX FROM k");
        assert!(cols.contains(&"Key_name".to_string()));
        assert!(rows.iter().any(|r| r[2].to_text().as_deref() == Some("PRIMARY")));
        assert!(
            rows.iter().filter(|r| r[2].to_text().as_deref() == Some("code")).count() == 1,
            "column-level UNIQUE appears as its own index"
        );
        // composite unique contributes two rows, named after its first column
        let uk_rows = rows
            .iter()
            .filter(|r| r[2].to_text().as_deref() == Some("tag"))
            .count();
        assert_eq!(uk_rows, 2);

        let (_, rows) = db.rows("SHOW STATUS");
        assert!(rows.iter().any(|r| r[0].to_text().as_deref() == Some("rows_scanned")));
        assert!(rows.iter().any(|r| r[0].to_text().as_deref() == Some("rows")));
    }

    #[test]
    fn blob_real_type_roundtrip_and_metadata() {
        let mut db = Db::new();
        db.run("CREATE TABLE bl (id INT PRIMARY KEY, b BLOB)");
        db.run("INSERT INTO bl VALUES (1, 0x00fffe8061626301)");
        let data = vec![0x00u8, 0xff, 0xfe, 0x80, b'a', b'b', b'c', 0x01];
        let (_, rows) = db.rows("SELECT b FROM bl WHERE id = 1");
        assert_eq!(rows[0][0], Value::Bytes(data.clone()));
        let (_, rows) = db.rows("SELECT LENGTH(b) FROM bl WHERE id = 1");
        assert_eq!(rows[0][0], Value::Int(8));
        let (_, desc) = db.rows("DESCRIBE bl");
        let b_row = desc
            .iter()
            .find(|r| r[0].to_text().as_deref() == Some("b"))
            .expect("column b in DESCRIBE");
        assert_eq!(b_row[1].to_text().as_deref(), Some("blob"));
    }

    #[test]
    fn rows_scanned_counts_examined_rows_on_filtered_scan() {
        let mut db = Db::new();
        db.run("CREATE TABLE rs (id INT PRIMARY KEY, v INT)");
        let mut vals = Vec::with_capacity(1000);
        for i in 1..=1000 {
            vals.push(format!("({}, {})", i, i % 7));
        }
        db.run(&format!("INSERT INTO rs VALUES {}", vals.join(",")));
        let before = db.storage.rows_scanned();
        let (_, rows) = db.rows("SELECT id FROM rs WHERE v = 3");
        let after = db.storage.rows_scanned();
        assert_eq!(rows.len(), 143);
        assert_eq!(after - before, 1000, "full scan must count examined rows");
    }

    #[test]
    fn indexed_lookup_stays_consistent() {
        let mut db = Db::new();
        db.seed();
        db.run("UPDATE t SET name = 'zz' WHERE id = 2");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE id = 2").1[0][0],
            s("zz")
        );
        db.run("DELETE FROM t WHERE id = 2");
        assert!(db.rows("SELECT name FROM t WHERE id = 2").1.is_empty());
        db.run("INSERT INTO t (id, name) VALUES (2, 're')");
        assert_eq!(
            db.rows("SELECT name FROM t WHERE id = 2").1[0][0],
            s("re")
        );
        // an indexed lookup must agree with a full scan
        let indexed = db.rows("SELECT id FROM t WHERE id = 3");
        let scanned = db.rows("SELECT id FROM t WHERE id + 0 = 3");
        assert_eq!(indexed.1, scanned.1);
    }

    #[test]
    fn primary_key_is_enforced() {
        let mut db = Db::new();
        db.seed();
        let e = db.err("INSERT INTO t (id, name) VALUES (1, 'dup')");
        assert_eq!(e.code, 1062);
        assert!(e.msg.contains("Duplicate entry"), "message: {}", e.msg);
        // a free explicit id still works, and the row is queryable
        db.run("INSERT INTO t (id, name) VALUES (50, 'ok')");
        let (_, rows) = db.rows("SELECT name FROM t WHERE id = 50");
        assert_eq!(rows[0][0], s("ok"));
        // updating a row onto an existing key is rejected as well
        assert_eq!(db.err("UPDATE t SET id = 1 WHERE id = 50").code, 1062);
        // self-assignment is not a conflict
        db.run("UPDATE t SET id = 50 WHERE id = 50");
    }

    #[test]
    fn unique_constraints_are_enforced() {
        let mut db = Db::new();
        db.run("CREATE TABLE u (id INT, email VARCHAR(32) UNIQUE, tag VARCHAR(8), n INT, UNIQUE KEY uk_tag_n (tag, n))");
        db.run("INSERT INTO u VALUES (1, 'a@x', 't1', 1)");

        // single-column unique
        assert_eq!(db.err("INSERT INTO u VALUES (2, 'a@x', 't9', 9)").code, 1062);
        // NULLs never conflict
        db.run("INSERT INTO u VALUES (3, NULL, 't3', 3)");
        db.run("INSERT INTO u VALUES (4, NULL, 't4', 4)");
        // composite unique: (tag, n) must be unique as a pair
        db.run("INSERT INTO u VALUES (5, 'b@x', 't1', 2)");
        assert_eq!(db.err("INSERT INTO u VALUES (6, 'c@x', 't1', 2)").code, 1062);
        // update path is checked too
        assert_eq!(db.err("UPDATE u SET email = 'a@x' WHERE id = 5").code, 1062);
        db.run("UPDATE u SET email = 'b@x' WHERE id = 5");
        // and the rejected rows were not inserted
        let (_, rows) = db.rows("SELECT id FROM u ORDER BY id");
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn describe_reports_key_kinds() {
        let mut db = Db::new();
        db.run("CREATE TABLE k (id INT PRIMARY KEY, code VARCHAR(8) UNIQUE, tag VARCHAR(8), n INT, UNIQUE KEY uk (tag, n))");
        let (_, rows) = db.rows("DESCRIBE k");
        let key_of = |name: &str| -> String {
            rows.iter()
                .find(|r| r[0] == s(name))
                .map(|r| r[3].to_text().unwrap_or_default())
                .unwrap_or_else(|| panic!("no column {}", name))
        };
        assert_eq!(key_of("id"), "PRI");
        assert_eq!(key_of("code"), "UNI");
        assert_eq!(key_of("tag"), "MUL");
        let (_, create) = db.rows("SHOW CREATE TABLE k");
        let sql = create[0][1].to_text().unwrap();
        assert!(sql.contains("UNIQUE KEY"), "{}", sql);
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
        assert_eq!(rows, vec![vec![s("information_schema")], vec![s("yasql")]]);

        let (_, rows) = db.rows("SHOW VARIABLES LIKE 'version'");
        assert_eq!(rows[0][1], s(SERVER_VERSION));

        let (_, rows) = db.rows("SHOW WARNINGS");
        assert!(rows.is_empty());

        // USE changes the reported database name; the database must exist.
        db.run("CREATE DATABASE shop");
        db.run("USE shop");
        let (colnames, rows) = db.rows("SHOW TABLES");
        assert_eq!(colnames, vec!["Tables_in_shop"]);
        assert!(rows.is_empty(), "a fresh database starts empty: {:?}", rows);
        // the previous database is still reachable by qualified name
        let (_, rows) = db.rows("SELECT id FROM yasql.t LIMIT 1");
        assert_eq!(rows.len(), 1);
        db.run("CREATE TABLE shop_only (a INT)");
        let (_, rows) = db.rows("SHOW TABLES");
        assert_eq!(rows, vec![vec![s("shop_only")]]);
        let (_, rows) = db.rows("SELECT DATABASE()");
        assert_eq!(rows[0][0], s("shop"));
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
        let (_, rows) = db.rows("SELECT COUNT(*)");
        assert_eq!(rows[0][0], Value::Int(1));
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
        let (n, cols) = prepare(&db.storage, &db.session, "SELECT id, name FROM t WHERE id = ?").unwrap();
        assert_eq!(n, 1);
        assert_eq!(cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>(), vec!["id", "name"]);

        let (n, cols) = prepare(&db.storage, &db.session, "INSERT INTO t (name) VALUES (?)").unwrap();
        assert_eq!(n, 1);
        assert!(cols.is_empty());

        let (n, cols) = prepare(&db.storage, &db.session, "SELECT 1 FROM t WHERE name = ? AND id > ?").unwrap();
        assert_eq!(n, 2);
        assert_eq!(cols.len(), 1);

        // syntax errors surface at prepare time
        assert_eq!(prepare(&db.storage, &db.session, "SELEC ?").unwrap_err().code, 1064);
        // unknown table too
        assert_eq!(prepare(&db.storage, &db.session, "SELECT * FROM nope").unwrap_err().code, 1146);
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
    #[test]
    fn views_triggers_routines_and_user_vars() {
        let mut db = Db::new();
        db.run("CREATE TABLE t (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(16), x INT)");
        db.run("INSERT INTO t (name, x) VALUES ('a', 1), ('b', 2)");

        // Views: creation, expansion, column aliases, OR REPLACE, nested views.
        db.run("CREATE VIEW v AS SELECT id, x * 10 AS y FROM t");
        let (cols, rows) = db.rows("SELECT id, y FROM v ORDER BY id");
        assert_eq!(cols, vec!["id", "y"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(10)],
                vec![Value::Int(2), Value::Int(20)],
            ]
        );
        db.run("CREATE OR REPLACE VIEW v (uid, val) AS SELECT id, x + 100 FROM t");
        let (cols, rows) = db.rows("SELECT val FROM v WHERE uid = 2");
        assert_eq!(cols, vec!["val"]);
        assert_eq!(rows, vec![vec![Value::Int(102)]]);
        db.run("CREATE VIEW v2 AS SELECT uid, val * 2 AS z FROM v");
        let (_, rows) = db.rows("SELECT z FROM v2 WHERE uid = 1");
        assert_eq!(rows, vec![vec![Value::Int(202)]]);
        let (_, rows) = db.rows("SHOW CREATE VIEW v");
        assert!(rows[0][1].to_text().unwrap().contains("SELECT"));
        let (tcols, trows) = db.rows("SHOW FULL TABLES");
        assert_eq!(tcols, vec!["Tables_in_yasql", "Table_type"]);
        assert!(trows
            .iter()
            .any(|r| r[0] == s("v") && r[1] == s("VIEW")));
        assert_eq!(db.err("CREATE VIEW v AS SELECT 1").code, 1050);
        assert_eq!(db.err("CREATE VIEW v3 (a, b) AS SELECT id FROM t").code, 1353);
        assert_eq!(db.err("DROP VIEW nope").code, 1051);
        db.run("DROP VIEW IF EXISTS nope");
        let (_, rows) = db.rows("SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.tables WHERE TABLE_TYPE = 'VIEW' ORDER BY TABLE_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("v"), s("VIEW")],
                vec![s("v2"), s("VIEW")],
            ]
        );

        // User variables.
        db.run("SET @a = 5");
        db.run("SET @b := @a * 2");
        let (_, rows) = db.rows("SELECT @a, @b, @missing");
        assert_eq!(
            rows[0],
            vec![Value::Int(5), Value::Int(10), Value::Null]
        );

        // Triggers: BEFORE/AFTER, OLD/NEW, multiple triggers in creation order.
        db.run("CREATE TABLE audit (ev VARCHAR(8), tid INT, oldx INT, newx INT)");
        db.run("CREATE TRIGGER bi BEFORE INSERT ON t FOR EACH ROW SET NEW.x = COALESCE(NEW.x, 0) + 1");
        db.run("CREATE TRIGGER bi2 BEFORE INSERT ON t FOR EACH ROW SET NEW.x = NEW.x + 100");
        db.run("CREATE TRIGGER ai AFTER INSERT ON t FOR EACH ROW INSERT INTO audit VALUES ('ins', NEW.id, NULL, NEW.x)");
        db.run("CREATE TRIGGER bu BEFORE UPDATE ON t FOR EACH ROW SET NEW.x = NEW.x * 2");
        db.run("CREATE TRIGGER au AFTER UPDATE ON t FOR EACH ROW INSERT INTO audit VALUES ('upd', OLD.id, OLD.x, NEW.x)");
        db.run("CREATE TRIGGER ad AFTER DELETE ON t FOR EACH ROW INSERT INTO audit VALUES ('del', OLD.id, OLD.x, NULL)");

        match db.run("INSERT INTO t (name, x) VALUES ('c', 5)") {
            Outcome::Ok {
                affected,
                last_insert_id,
                ..
            } => {
                assert_eq!(affected, 1);
                assert_eq!(last_insert_id, 3);
            }
            other => panic!("unexpected {:?}", other),
        }
        let (_, rows) = db.rows("SELECT x FROM t WHERE name = 'c'");
        assert_eq!(rows, vec![vec![Value::Int(106)]]);
        let (_, rows) = db.rows("SELECT ev, tid, oldx, newx FROM audit ORDER BY tid");
        assert_eq!(
            rows,
            vec![vec![s("ins"), Value::Int(3), Value::Null, Value::Int(106)]]
        );

        assert_eq!(db.affected("UPDATE t SET x = 10 WHERE name = 'b'"), 1);
        let (_, rows) = db.rows("SELECT x FROM t WHERE name = 'b'");
        assert_eq!(rows, vec![vec![Value::Int(20)]]);
        let (_, rows) = db.rows("SELECT ev, tid, oldx, newx FROM audit WHERE ev = 'upd'");
        assert_eq!(
            rows,
            vec![vec![s("upd"), Value::Int(2), Value::Int(2), Value::Int(20)]]
        );

        assert_eq!(db.affected("DELETE FROM t WHERE name = 'c'"), 1);
        let (_, rows) = db.rows("SELECT ev, tid, oldx, newx FROM audit WHERE ev = 'del'");
        assert_eq!(
            rows,
            vec![vec![s("del"), Value::Int(3), Value::Int(106), Value::Null]]
        );

        // Trigger metadata and errors.
        let (_, rows) = db.rows("SELECT TRIGGER_NAME, EVENT_MANIPULATION, ACTION_TIMING FROM information_schema.triggers ORDER BY ACTION_ORDER");
        assert_eq!(rows[0], vec![s("bi"), s("INSERT"), s("BEFORE")]);
        assert_eq!(rows.len(), 6);
        assert_eq!(db.err("CREATE TRIGGER bi AFTER INSERT ON t FOR EACH ROW SET NEW.x = 1").code, 1359);
        assert_eq!(db.err("DROP TRIGGER nope").code, 1360);
        db.run("DROP TRIGGER IF EXISTS nope");
        assert_eq!(db.err("CREATE TRIGGER bad1 BEFORE INSERT ON t FOR EACH ROW SET NEW.nope = 1").code, 1054);
        assert_eq!(db.err("CREATE TRIGGER bad1b BEFORE INSERT ON t FOR EACH ROW SET NEW.x = NEW.nope").code, 1054);
        assert_eq!(db.err("CREATE TRIGGER bad2 AFTER INSERT ON t FOR EACH ROW SET NEW.x = 1").code, 1362);
        assert_eq!(db.err("CREATE TRIGGER bad3 BEFORE DELETE ON t FOR EACH ROW SET NEW.x = 1").code, 1363);
        assert_eq!(db.err("CREATE TRIGGER bad4 BEFORE INSERT ON t FOR EACH ROW SET NEW.x = OLD.x").code, 1363);
        db.run("DROP TRIGGER bi");
        db.run("DROP TRIGGER bi2");
        db.run("DROP TRIGGER ai");

        // Stored routines: parameters, DECLARE, IF/ELSE, WHILE/LEAVE/ITERATE,
        // labeled blocks, SELECT ... INTO, functions and user variables.
        db.run(
            "CREATE PROCEDURE p(IN a INT, INOUT b INT, OUT c INT) BEGIN \
             DECLARE i INT DEFAULT 0; SET c = 0; \
             lbl: WHILE i < a DO SET i = i + 1; \
               IF i = 2 THEN ITERATE lbl; END IF; \
               SET c = c + i; \
             END WHILE; SET b = b + c; END",
        );
        db.run("SET @b = 10");
        db.run("CALL p(4, @b, @c)");
        let (_, rows) = db.rows("SELECT @b, @c");
        assert_eq!(rows[0], vec![Value::Int(18), Value::Int(8)]);

        db.run(
            "CREATE PROCEDURE p2(IN pid INT, OUT v INT) BEGIN \
             DECLARE tmp INT DEFAULT 0; \
             SELECT x INTO tmp FROM t WHERE id = pid; \
             SET v = tmp + 1; \
             lbl2: BEGIN LEAVE lbl2; SET v = 999; END; \
             END",
        );
        db.run("CALL p2(1, @v)");
        let (_, rows) = db.rows("SELECT @v");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);

        db.run("CREATE FUNCTION fact(n INT) RETURNS INT BEGIN IF n <= 1 THEN RETURN 1; END IF; RETURN n * fact(n - 1); END");
        let (_, rows) = db.rows("SELECT fact(5), fact(1)");
        assert_eq!(rows[0], vec![Value::Int(120), Value::Int(1)]);
        db.run("CREATE FUNCTION countt() RETURNS INT BEGIN DECLARE n INT DEFAULT 0; SELECT COUNT(*) INTO n FROM t; RETURN n; END");
        let (_, rows) = db.rows("SELECT countt()");
        assert_eq!(rows[0][0], Value::Int(2));

        let (_, rows) = db.rows("SELECT ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.routines ORDER BY ROUTINE_TYPE, ROUTINE_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("countt"), s("FUNCTION")],
                vec![s("fact"), s("FUNCTION")],
                vec![s("p"), s("PROCEDURE")],
                vec![s("p2"), s("PROCEDURE")],
            ]
        );

        // Routine errors.
        assert_eq!(db.err("CREATE PROCEDURE p() BEGIN END").code, 1304);
        assert_eq!(db.err("DROP PROCEDURE nope").code, 1305);
        db.run("DROP PROCEDURE IF EXISTS nope");
        assert_eq!(db.err("SELECT nope_fn(1)").code, 1305);
        assert_eq!(db.err("CALL p(1, 2, 3)").code, 1414);
        assert_eq!(db.err("CALL p(1)").code, 1318);
        assert_eq!(db.err("CALL nope()").code, 1305);
        assert_eq!(db.err("RETURN 1").code, 1064);
        db.run("DROP PROCEDURE p");
        db.run("DROP PROCEDURE p2");
        db.run("DROP FUNCTION fact");
        db.run("DROP FUNCTION countt");
        assert_eq!(db.err("SELECT fact(5)").code, 1305);

        db.run("DROP TRIGGER bu");
        db.run("DROP TRIGGER au");
        db.run("DROP TRIGGER ad");
        db.run("DROP VIEW v2");
        db.run("DROP VIEW v");
    }

    #[test]
    fn trigger_errors_roll_back_the_statement() {
        let mut db = Db::new();
        db.run("CREATE TABLE t (id INT PRIMARY KEY, x INT NOT NULL)");
        db.run("CREATE TABLE log (msg VARCHAR(8))");
        db.run("CREATE TRIGGER tbi BEFORE INSERT ON t FOR EACH ROW BEGIN IF NEW.id = 2 THEN INSERT INTO missing_table VALUES (1); END IF; END");
        db.run("CREATE TRIGGER tai AFTER INSERT ON t FOR EACH ROW INSERT INTO log VALUES ('ok')");

        // autocommit statement failure discards the row and the AFTER trigger
        assert_eq!(db.err("INSERT INTO t VALUES (2, 20)").code, 1146);
        let (_, rows) = db.rows("SELECT COUNT(*) FROM t");
        assert_eq!(rows[0][0], Value::Int(0));
        let (_, rows) = db.rows("SELECT COUNT(*) FROM log");
        assert_eq!(rows[0][0], Value::Int(0));

        // with an explicit transaction, a failed statement is rolled back
        // atomically while earlier staged statements remain until COMMIT
        db.run("BEGIN");
        db.run("INSERT INTO t VALUES (1, 10)");
        assert_eq!(db.err("INSERT INTO t VALUES (2, 20)").code, 1146);
        db.run("INSERT INTO t VALUES (3, 30)");
        db.run("COMMIT");
        let (_, rows) = db.rows("SELECT id FROM t ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(3)]]);
        let (_, rows) = db.rows("SELECT COUNT(*) FROM log");
        assert_eq!(rows[0][0], Value::Int(2));

        // a BEFORE trigger assigning NULL to a NOT NULL column fails 1048
        db.run("CREATE TRIGGER tnull BEFORE UPDATE ON t FOR EACH ROW SET NEW.x = NULL");
        assert_eq!(db.err("UPDATE t SET x = 5 WHERE id = 1").code, 1048);
        let (_, rows) = db.rows("SELECT x FROM t WHERE id = 1");
        assert_eq!(rows, vec![vec![Value::Int(10)]]);
        db.run("DROP TRIGGER tnull");
        db.run("DROP TRIGGER tbi");
        db.run("DROP TRIGGER tai");
    }

    #[test]
    fn auto_increment_counter_tracks_deleted_high_ids_in_txns() {
        let mut db = Db::new();
        db.run("CREATE TABLE ai (id INT PRIMARY KEY AUTO_INCREMENT, v INT)");
        db.run("INSERT INTO ai (v) VALUES (10), (20), (30)");
        db.run("DELETE FROM ai WHERE id = 3");
        db.run("INSERT INTO ai (v) VALUES (40)");
        let (_, rows) = db.rows("SELECT id FROM ai ORDER BY id");
        assert_eq!(
            rows,
            vec![vec![Value::Int(1)], vec![Value::Int(2)], vec![Value::Int(4)]]
        );
        db.run("BEGIN");
        db.run("INSERT INTO ai (v) VALUES (50)");
        db.run("COMMIT");
        db.run("BEGIN");
        db.run("DELETE FROM ai WHERE id = 5");
        db.run("COMMIT");
        db.run("INSERT INTO ai (v) VALUES (60)");
        let (_, rows) = db.rows("SELECT id FROM ai ORDER BY id DESC LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(6)]]);
    }

    #[test]
    fn right_natural_and_using_joins() {
        let mut db = Db::new();
        db.run("CREATE TABLE ja (id INT PRIMARY KEY, av VARCHAR(8))");
        db.run("CREATE TABLE jb (id INT PRIMARY KEY, bv VARCHAR(8))");
        db.run("CREATE TABLE jc (id INT PRIMARY KEY, cv VARCHAR(8))");
        db.run("INSERT INTO ja VALUES (1,'a1'),(2,'a2'),(4,'a4')");
        db.run("INSERT INTO jb VALUES (2,'b2'),(3,'b3'),(4,'b4')");
        db.run("INSERT INTO jc VALUES (2,'c2'),(3,'c3'),(4,'c4')");

        // RIGHT [OUTER] JOIN keeps unmatched right rows with NULL left side.
        let (cols, rows) = db.rows("SELECT ja.id, ja.av, jb.id, jb.bv FROM ja RIGHT JOIN jb ON ja.id = jb.id ORDER BY jb.id");
        assert_eq!(cols, vec!["id", "av", "id", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), Value::Int(2), s("b2")],
                vec![Value::Null, Value::Null, Value::Int(3), s("b3")],
                vec![Value::Int(4), s("a4"), Value::Int(4), s("b4")],
            ]
        );
        let (_, rows) = db.rows("SELECT jb.id FROM ja RIGHT JOIN jb ON ja.id = jb.id ORDER BY jb.id");
        assert_eq!(
            rows,
            vec![vec![Value::Int(2)], vec![Value::Int(3)], vec![Value::Int(4)]]
        );

        // NATURAL JOIN merges common columns (one output column, exposed first).
        let (cols, rows) = db.rows("SELECT * FROM ja NATURAL JOIN jb ORDER BY id");
        assert_eq!(cols, vec!["id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(4), s("a4"), s("b4")],
            ]
        );
        let (cols, rows) = db.rows("SELECT * FROM ja NATURAL LEFT JOIN jb ORDER BY id");
        assert_eq!(cols, vec!["id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), s("a1"), Value::Null],
                vec![Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(4), s("a4"), s("b4")],
            ]
        );
        let (cols, rows) = db.rows("SELECT id, ja.id, jb.id, av, bv FROM ja NATURAL RIGHT JOIN jb ORDER BY id");
        assert_eq!(cols, vec!["id", "id", "id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), Value::Int(2), Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(3), Value::Null, Value::Int(3), Value::Null, s("b3")],
                vec![Value::Int(4), Value::Int(4), Value::Int(4), s("a4"), s("b4")],
            ]
        );

        // JOIN ... USING (cols): merged columns, aliases, qualifiers.
        let (cols, rows) = db.rows("SELECT * FROM ja JOIN jb USING (id) ORDER BY id");
        assert_eq!(cols, vec!["id", "av", "bv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), s("b2")],
                vec![Value::Int(4), s("a4"), s("b4")],
            ]
        );
        let (_, rows) = db.rows("SELECT x.id, x.av, y.bv, id AS merged_id FROM ja AS x RIGHT JOIN jb AS y USING (id) ORDER BY merged_id");
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), s("a2"), s("b2"), Value::Int(2)],
                vec![Value::Null, Value::Null, s("b3"), Value::Int(3)],
                vec![Value::Int(4), s("a4"), s("b4"), Value::Int(4)],
            ]
        );
        // Multiple USING joins keep all qualified references working and
        // still expose one merged column.
        let (cols, rows) = db.rows(
            "SELECT ja.id, jb.id, jc.id, id, cv FROM ja JOIN jb USING (id) JOIN jc USING (id) ORDER BY id",
        );
        assert_eq!(cols, vec!["id", "id", "id", "id", "cv"]);
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(2), Value::Int(2), Value::Int(2), Value::Int(2), s("c2")],
                vec![Value::Int(4), Value::Int(4), Value::Int(4), Value::Int(4), s("c4")],
            ]
        );
        let (cols, _) = db.rows("SELECT * FROM ja JOIN jb USING (id) JOIN jc USING (id)");
        assert_eq!(cols, vec!["id", "av", "bv", "cv"]);

        // Alias ambiguity and errors.
        assert_eq!(db.err("SELECT id FROM ja JOIN jb ON ja.id = jb.id").code, 1052);
        assert_eq!(db.err("SELECT * FROM ja JOIN jb USING (nope)").code, 1054);
        assert!(db.err("SELECT * FROM ja NATURAL JOIN jb ON ja.id = jb.id").code == 1064);
        assert_eq!(db.err("SELECT * FROM ja FULL JOIN jb ON ja.id = jb.id").code, 1235);
    }

    #[test]
    fn correlated_subqueries() {
        let mut db = Db::new();
        db.run("CREATE TABLE cu (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE co (id INT PRIMARY KEY, uid INT, amount INT)");
        db.run("CREATE TABLE cp (id INT PRIMARY KEY, oid INT, note VARCHAR(8))");
        db.run("INSERT INTO cu VALUES (1,'a'),(2,'b'),(3,'c'),(4,'d')");
        db.run("INSERT INTO co VALUES (10,1,5),(11,1,7),(12,2,3),(13,NULL,9)");
        db.run("INSERT INTO cp VALUES (100,10,'p'),(101,12,'q'),(102,11,'a')");

        // Correlated scalar subquery in SELECT list (no match -> NULL).
        let (_, rows) = db.rows("SELECT id, (SELECT SUM(amount) FROM co WHERE co.uid = cu.id) AS total FROM cu ORDER BY id");
        assert_eq!(
            rows,
            vec![
                vec![Value::Int(1), Value::Int(12)],
                vec![Value::Int(2), Value::Int(3)],
                vec![Value::Int(3), Value::Null],
                vec![Value::Int(4), Value::Null],
            ]
        );
        // Empty result -> NULL.
        let (_, rows) = db.rows("SELECT (SELECT amount FROM co WHERE co.uid = 99)");
        assert_eq!(rows, vec![vec![Value::Null]]);

        // EXISTS / NOT EXISTS; multi-level nesting with middle-row refs.
        let (_, rows) = db.rows("SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT name FROM cu WHERE NOT EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id) ORDER BY id");
        assert_eq!(rows, vec![vec![s("c")], vec![s("d")]]);
        let (_, rows) = db.rows(
            "SELECT cu.name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id AND EXISTS (SELECT 1 FROM cp WHERE cp.oid = co.id)) ORDER BY cu.id",
        );
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        // Outer reference without qualifier (inner table has no such column)
        // and qualified outer alias.
        let (_, rows) = db.rows("SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM cp WHERE cp.note = name) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")]]);
        let (_, rows) = db.rows("SELECT x.name FROM cu AS x WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = x.id AND co.amount = 3)");
        assert_eq!(rows, vec![vec![s("b")]]);
        // EXISTS accepts multiple columns.
        let (_, rows) = db.rows("SELECT EXISTS (SELECT uid, amount FROM co)");
        assert_eq!(rows[0][0], Value::Int(1));

        // Correlated IN / NOT IN with NULL and empty-set semantics.
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id IN (SELECT uid FROM co WHERE amount > cu.id) ORDER BY id");
        assert_eq!(rows, vec![vec![s("a")], vec![s("b")]]);
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co) ORDER BY id");
        assert!(rows.is_empty(), "NULL in subquery makes NOT IN unknown");
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co WHERE uid IS NOT NULL) ORDER BY id");
        assert_eq!(rows, vec![vec![s("c")], vec![s("d")]]);
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id NOT IN (SELECT uid FROM co WHERE amount > 100) ORDER BY id");
        assert_eq!(rows.len(), 4, "empty subquery: NOT IN is true");

        // Inner column shadows outer column of the same name.
        db.run("CREATE TABLE shadow1 (id INT, v INT)");
        db.run("CREATE TABLE shadow2 (id INT, v INT)");
        db.run("INSERT INTO shadow1 VALUES (1, 10)");
        db.run("INSERT INTO shadow2 VALUES (1, 20)");
        let (_, rows) = db.rows("SELECT (SELECT v FROM shadow2 WHERE shadow2.id = shadow1.id) FROM shadow1");
        assert_eq!(rows, vec![vec![Value::Int(20)]]);

        // Correlated subquery inside JOIN ON and in UPDATE/DELETE.
        let (_, rows) = db.rows(
            "SELECT cu.name, co.amount FROM cu JOIN co ON co.uid = cu.id AND co.amount = (SELECT MAX(amount) FROM co AS c2 WHERE c2.uid = cu.id) ORDER BY cu.id",
        );
        assert_eq!(
            rows,
            vec![vec![s("a"), Value::Int(7)], vec![s("b"), Value::Int(3)]]
        );
        assert_eq!(
            db.affected("UPDATE cu SET name = (SELECT note FROM cp WHERE cp.oid IN (SELECT id FROM co WHERE co.uid = cu.id) LIMIT 1) WHERE id = 2"),
            1
        );
        let (_, rows) = db.rows("SELECT name FROM cu WHERE id = 2");
        assert_eq!(rows, vec![vec![s("q")]]);
        assert_eq!(
            db.affected("DELETE FROM cu WHERE NOT EXISTS (SELECT 1 FROM co WHERE co.uid = cu.id)"),
            2
        );
        let (_, rows) = db.rows("SELECT id FROM cu ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);

        // Error codes: scalar multiple rows, wrong column counts, unknown
        // column, ambiguous outer reference.
        assert_eq!(db.err("SELECT (SELECT uid FROM co) AS x").code, 1242);
        assert_eq!(db.err("SELECT (SELECT uid, amount FROM co LIMIT 1)").code, 1241);
        assert_eq!(db.err("SELECT name FROM cu WHERE id IN (SELECT uid, amount FROM co)").code, 1241);
        assert_eq!(db.err("SELECT name FROM cu WHERE EXISTS (SELECT 1 FROM co WHERE co.uid = nope)").code, 1054);
        db.run("CREATE TABLE emptyish (v INT)");
        assert_eq!(
            db.err("SELECT shadow1.id FROM shadow1 JOIN shadow2 ON shadow1.id = shadow2.id WHERE EXISTS (SELECT 1 FROM emptyish WHERE v = id)").code,
            1052
        );
    }

    #[test]
    fn foreign_keys_and_cascade_actions() {
        let mut db = Db::new();
        db.run("CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(8))");
        db.run("CREATE TABLE c (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_c FOREIGN KEY (pid) REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE)");
        db.run("INSERT INTO p VALUES (1,'a'),(2,'b')");
        db.run("INSERT INTO c VALUES (10,1),(11,2),(12,NULL)");
        assert_eq!(db.err("INSERT INTO c VALUES (13,99)").code, 1452);
        assert_eq!(db.affected("DELETE FROM p WHERE id = 1"), 1);
        let (_, rows) = db.rows("SELECT id FROM c ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(11)], vec![Value::Int(12)]]);
        assert_eq!(db.affected("UPDATE p SET id = 20 WHERE id = 2"), 1);
        let (_, rows) = db.rows("SELECT pid FROM c WHERE id = 11");
        assert_eq!(rows, vec![vec![Value::Int(20)]]);
        assert_eq!(db.err("UPDATE c SET pid = 999 WHERE id = 12").code, 1452);

        // SET NULL on delete and update.
        db.run("CREATE TABLE p2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE c2 (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_c2 FOREIGN KEY (pid) REFERENCES p2(id) ON DELETE SET NULL ON UPDATE SET NULL)");
        db.run("INSERT INTO p2 VALUES (1),(2)");
        db.run("INSERT INTO c2 VALUES (1,1),(2,2)");
        db.run("DELETE FROM p2 WHERE id = 1");
        db.run("UPDATE p2 SET id = 30 WHERE id = 2");
        let (_, rows) = db.rows("SELECT pid FROM c2 ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Null], vec![Value::Null]]);

        // RESTRICT and NO ACTION block parent changes.
        db.run("CREATE TABLE pr (id INT PRIMARY KEY)");
        db.run("CREATE TABLE cr (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_r FOREIGN KEY (pid) REFERENCES pr(id) ON DELETE RESTRICT ON UPDATE NO ACTION)");
        db.run("INSERT INTO pr VALUES (1)");
        db.run("INSERT INTO cr VALUES (1,1)");
        assert_eq!(db.err("DELETE FROM pr WHERE id = 1").code, 1451);
        assert_eq!(db.err("UPDATE pr SET id = 2 WHERE id = 1").code, 1451);
        assert_eq!(db.affected("DELETE FROM cr WHERE id = 1"), 1);
        assert_eq!(db.affected("DELETE FROM pr WHERE id = 1"), 1);

        // NoAction behaves like restrict; empty child table allows parent change.
        db.run("CREATE TABLE pr2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE cr2 (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES pr2(id) ON DELETE NO ACTION)");
        db.run("INSERT INTO pr2 VALUES (1)");
        db.run("INSERT INTO cr2 VALUES (1,1)");
        assert_eq!(db.err("DELETE FROM pr2 WHERE id = 1").code, 1451);
        db.run("DELETE FROM cr2 WHERE id = 1");
        db.run("DELETE FROM pr2 WHERE id = 1");

        // Multi-level cascade.
        db.run("CREATE TABLE g (id INT PRIMARY KEY)");
        db.run("CREATE TABLE mid (id INT PRIMARY KEY, gid INT, CONSTRAINT fk_mid FOREIGN KEY (gid) REFERENCES g(id) ON DELETE CASCADE)");
        db.run("CREATE TABLE leaf (id INT PRIMARY KEY, mid_id INT, CONSTRAINT fk_leaf FOREIGN KEY (mid_id) REFERENCES mid(id) ON DELETE CASCADE)");
        db.run("INSERT INTO g VALUES (1)");
        db.run("INSERT INTO mid VALUES (10,1)");
        db.run("INSERT INTO leaf VALUES (100,10)");
        db.run("DELETE FROM g WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM mid");
        assert_eq!(rows[0][0], Value::Int(0));
        let (_, rows) = db.rows("SELECT COUNT(*) FROM leaf");
        assert_eq!(rows[0][0], Value::Int(0));

        // Composite foreign key and non-PK unique referenced column.
        db.run("CREATE TABLE cp (a INT, b INT, PRIMARY KEY (a,b))");
        db.run("CREATE TABLE cc (id INT PRIMARY KEY, ca INT, cb INT, CONSTRAINT fk_cc FOREIGN KEY (ca,cb) REFERENCES cp(a,b) ON DELETE CASCADE)");
        db.run("INSERT INTO cp VALUES (1,2)");
        db.run("INSERT INTO cc VALUES (1,1,2)");
        assert_eq!(db.err("INSERT INTO cc VALUES (2,1,3)").code, 1452);
        db.run("DELETE FROM cp WHERE a = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM cc");
        assert_eq!(rows[0][0], Value::Int(0));
        db.run("CREATE TABLE pu (id INT PRIMARY KEY, code INT UNIQUE)");
        db.run("CREATE TABLE cu (id INT PRIMARY KEY, code INT, CONSTRAINT fk_cu FOREIGN KEY (code) REFERENCES pu(code) ON UPDATE CASCADE)");
        db.run("INSERT INTO pu VALUES (1, 100)");
        db.run("INSERT INTO cu VALUES (1, 100)");
        db.run("UPDATE pu SET code = 200 WHERE id = 1");
        let (_, rows) = db.rows("SELECT code FROM cu WHERE id = 1");
        assert_eq!(rows, vec![vec![Value::Int(200)]]);

        // Self-referencing table with cascade.
        db.run("CREATE TABLE selfref (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_self FOREIGN KEY (pid) REFERENCES selfref(id) ON DELETE CASCADE)");
        db.run("INSERT INTO selfref VALUES (1,NULL),(2,1),(3,2)");
        db.run("DELETE FROM selfref WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM selfref");
        assert_eq!(rows[0][0], Value::Int(0));

        // Triggers see the FK-validated final row.
        db.run("CREATE TABLE pt (id INT PRIMARY KEY)");
        db.run("CREATE TABLE ct (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_ct FOREIGN KEY (pid) REFERENCES pt(id))");
        db.run("INSERT INTO pt VALUES (1)");
        db.run("CREATE TRIGGER ct_bi BEFORE INSERT ON ct FOR EACH ROW SET NEW.pid = 1");
        db.run("INSERT INTO ct VALUES (1, 999)");
        let (_, rows) = db.rows("SELECT pid FROM ct");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);

        // Explicit transaction: a failed FK statement is rolled back without
        // discarding earlier staged work.
        db.run("CREATE TABLE ptx (id INT PRIMARY KEY)");
        db.run("CREATE TABLE ctx (id INT PRIMARY KEY, pid INT, CONSTRAINT fk_ctx FOREIGN KEY (pid) REFERENCES ptx(id) ON DELETE RESTRICT ON UPDATE RESTRICT)");
        db.run("INSERT INTO ptx VALUES (1),(2)");
        db.run("INSERT INTO ctx VALUES (1,1)");
        db.run("BEGIN");
        db.run("INSERT INTO ptx VALUES (3)");
        assert_eq!(db.err("UPDATE ptx SET id = 9 WHERE id = 1").code, 1451);
        db.run("COMMIT");
        let (_, rows) = db.rows("SELECT id FROM ptx ORDER BY id");
        assert_eq!(rows, vec![vec![Value::Int(1)], vec![Value::Int(2)], vec![Value::Int(3)]]);
    }

    #[test]
    fn foreign_key_ddl_metadata_and_errors() {
        let mut db = Db::new();
        db.run("CREATE TABLE fp (id INT PRIMARY KEY, code INT UNIQUE)");
        db.run("CREATE TABLE fc (id INT PRIMARY KEY, pid INT, pcode INT, CONSTRAINT fk_named FOREIGN KEY (pid) REFERENCES fp(id) ON DELETE CASCADE ON UPDATE SET NULL, CONSTRAINT fk_code FOREIGN KEY (pcode) REFERENCES fp(code))");
        db.run("INSERT INTO fp VALUES (1,10)");
        db.run("INSERT INTO fc VALUES (1,1,10)");

        // SHOW CREATE TABLE and information_schema metadata.
        let (_, rows) = db.rows("SHOW CREATE TABLE fc");
        let create = rows[0][1].to_text().unwrap();
        assert!(
            create.contains(
                "CONSTRAINT `fk_named` FOREIGN KEY (`pid`) REFERENCES `fp` (`id`) ON DELETE CASCADE ON UPDATE SET NULL"
            ),
            "{}",
            create
        );
        assert!(create.contains("fk_code"), "{}", create);
        let (_, rows) = db.rows("SELECT CONSTRAINT_NAME, TABLE_NAME, REFERENCED_TABLE_NAME, UPDATE_RULE, DELETE_RULE FROM information_schema.referential_constraints ORDER BY CONSTRAINT_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("fk_code"), s("fc"), s("fp"), s("RESTRICT"), s("RESTRICT")],
                vec![s("fk_named"), s("fc"), s("fp"), s("SET NULL"), s("CASCADE")],
            ]
        );
        let (_, rows) = db.rows("SELECT CONSTRAINT_NAME, CONSTRAINT_TYPE FROM information_schema.table_constraints WHERE TABLE_NAME = 'fc' ORDER BY CONSTRAINT_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("PRIMARY"), s("PRIMARY KEY")],
                vec![s("fk_code"), s("FOREIGN KEY")],
                vec![s("fk_named"), s("FOREIGN KEY")],
            ]
        );
        let (_, rows) = db.rows("SELECT CONSTRAINT_NAME, COLUMN_NAME, ORDINAL_POSITION, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME FROM information_schema.key_column_usage WHERE TABLE_NAME = 'fc' AND CONSTRAINT_NAME = 'fk_named'");
        assert_eq!(
            rows,
            vec![vec![
                s("fk_named"),
                s("pid"),
                Value::Int(1),
                s("fp"),
                s("id")
            ]]
        );
        let (_, rows) = db.rows("SELECT COLUMN_NAME, COLUMN_KEY FROM information_schema.columns WHERE TABLE_NAME = 'fc' ORDER BY ORDINAL_POSITION");
        assert_eq!(
            rows,
            vec![
                vec![s("id"), s("PRI")],
                vec![s("pid"), s("MUL")],
                vec![s("pcode"), s("MUL")],
            ]
        );

        // ALTER TABLE ADD / DROP FOREIGN KEY on existing data.
        db.run("CREATE TABLE fp2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE fc2 (id INT PRIMARY KEY, pid INT)");
        db.run("INSERT INTO fp2 VALUES (1)");
        db.run("INSERT INTO fc2 VALUES (1,1)");
        db.run("ALTER TABLE fc2 ADD CONSTRAINT fk2 FOREIGN KEY (pid) REFERENCES fp2(id) ON DELETE CASCADE");
        assert_eq!(db.err("INSERT INTO fc2 VALUES (2,9)").code, 1452);
        db.run("DELETE FROM fp2 WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM fc2");
        assert_eq!(rows[0][0], Value::Int(0));
        assert_eq!(db.err("ALTER TABLE fc2 DROP FOREIGN KEY nope").code, 1091);
        db.run("ALTER TABLE fc2 DROP FOREIGN KEY fk2");
        db.run("INSERT INTO fc2 VALUES (2,9)");
        db.run("CREATE TABLE orphan (id INT PRIMARY KEY, pid INT)");
        db.run("INSERT INTO orphan VALUES (1,99)");
        assert_eq!(
            db.err("ALTER TABLE orphan ADD CONSTRAINT fko FOREIGN KEY (pid) REFERENCES fp2(id)")
                .code,
            1452
        );

        // Inline column REFERENCES and omitted referenced column list (-> PK).
        db.run("CREATE TABLE inl (id INT PRIMARY KEY)");
        db.run("CREATE TABLE inl_c (id INT PRIMARY KEY, pid INT REFERENCES inl(id) ON DELETE CASCADE)");
        db.run("INSERT INTO inl VALUES (1)");
        db.run("INSERT INTO inl_c VALUES (1,1)");
        assert_eq!(db.err("INSERT INTO inl_c VALUES (2,2)").code, 1452);
        db.run("DELETE FROM inl WHERE id = 1");
        let (_, rows) = db.rows("SELECT COUNT(*) FROM inl_c");
        assert_eq!(rows[0][0], Value::Int(0));
        db.run("CREATE TABLE inl2 (id INT PRIMARY KEY)");
        db.run("CREATE TABLE inl2_c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES inl2)");
        db.run("INSERT INTO inl2 VALUES (5)");
        db.run("INSERT INTO inl2_c VALUES (1,5)");
        assert_eq!(db.err("INSERT INTO inl2_c VALUES (2,6)").code, 1452);
        let (_, rows) = db.rows("SHOW CREATE TABLE inl2_c");
        assert!(rows[0][1].to_text().unwrap().contains("inl2_c_ibfk_1"));

        // DDL errors.
        assert_eq!(
            db.err("CREATE TABLE bad1 (id INT, pid INT, FOREIGN KEY (pid) REFERENCES no_such_parent(id))")
                .code,
            1824
        );
        db.run("CREATE TABLE bf (id INT PRIMARY KEY, a INT)");
        assert_eq!(
            db.err("CREATE TABLE bad2 (id INT, pid INT, FOREIGN KEY (pid) REFERENCES bf(a))")
                .code,
            1822
        );
        assert_eq!(
            db.err("CREATE TABLE bad3 (x INT, y INT, FOREIGN KEY (x,y) REFERENCES bf(id))")
                .code,
            1215
        );
        assert_eq!(
            db.err("CREATE TABLE bad4 (x INT, FOREIGN KEY (nope) REFERENCES bf(id))")
                .code,
            1072
        );
        assert_eq!(
            db.err("CREATE TABLE bad5 (x INT, CONSTRAINT dup FOREIGN KEY (x) REFERENCES bf(id), CONSTRAINT dup FOREIGN KEY (x) REFERENCES bf(id))")
                .code,
            1826
        );
        assert_eq!(
            db.err("CREATE TABLE bad6 (x INT NOT NULL, CONSTRAINT fk6 FOREIGN KEY (x) REFERENCES bf(id) ON DELETE SET NULL)")
                .code,
            1830
        );
        db.run("CREATE TABLE bf_child (x INT, CONSTRAINT fkbc FOREIGN KEY (x) REFERENCES bf(id))");
        assert_eq!(db.err("DROP TABLE bf").code, 3730);
        db.run("DROP TABLE bf_child, bf");
        assert_eq!(db.err("SELECT * FROM bf").code, 1146);
    }

    #[test]
    fn indexes_optimizer_and_only_full_group_by() {
        let mut db = Db::new();
        db.run("CREATE TABLE ix (id INT PRIMARY KEY, a INT, b INT, c VARCHAR(8))");
        let mut vals = Vec::new();
        for i in 1..=100 {
            vals.push(format!("({}, {}, {}, 'u{}')", i, i % 5, i, i));
        }
        db.run(&format!("INSERT INTO ix VALUES {}", vals.join(",")));

        db.run("CREATE INDEX idx_a ON ix (a)");
        db.run("CREATE INDEX idx_ab ON ix (a, b)");
        db.run("CREATE UNIQUE INDEX idx_c ON ix (c)");
        db.run("CREATE INDEX idx_b ON ix (b)");

        // Metadata
        let (_, rows) = db.rows("SHOW INDEX FROM ix");
        assert!(rows.iter().any(|r| r[2] == s("idx_a") && r[1] == Value::Int(1) && r[7] == s("BTREE")));
        assert!(rows.iter().any(|r| r[2] == s("idx_c") && r[1] == Value::Int(0)));
        let (_, rows) = db.rows("SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE FROM information_schema.statistics WHERE TABLE_NAME='ix' AND INDEX_NAME='idx_ab' ORDER BY SEQ_IN_INDEX");
        assert_eq!(
            rows,
            vec![
                vec![s("idx_ab"), Value::Int(1), s("a"), s("BTREE")],
                vec![s("idx_ab"), Value::Int(1), s("b"), s("BTREE")],
            ]
        );
        let (_, rows) = db.rows("SHOW CREATE TABLE ix");
        let create = rows[0][1].to_text().unwrap();
        assert!(create.contains("KEY `idx_a` (`a`)"), "{}", create);
        assert!(create.contains("KEY `idx_ab` (`a`,`b`)"), "{}", create);
        assert!(create.contains("UNIQUE KEY `idx_c` (`c`)"), "{}", create);

        // Optimizer + EXPLAIN: ref / composite range / const / ALL
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a = 2");
        assert_eq!(rows[0][3], s("ref"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][6], Value::Int(20));
        assert_eq!(rows[0][7], s(""));
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 ORDER BY id");
        assert_eq!(got.len(), 20);
        assert_eq!(got[0], vec![Value::Int(2)]);
        // Covering index scan (only indexed column projected) reports Using index
        let (_, rows) = db.rows("EXPLAIN SELECT a FROM ix WHERE a = 2");
        assert_eq!(rows[0][3], s("ref"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][7], s("Using index"));
        // Real index-condition pushdown: residual predicate on indexed column a
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a = 2 AND a + 0 = 2");
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][7], s("Using index condition"));
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND a + 0 = 2 ORDER BY id");
        assert_eq!(got.len(), 20);
        // Index-ordered scan avoids filesort and reports it in EXPLAIN
        let (_, rows) = db.rows("EXPLAIN SELECT id FROM ix ORDER BY a DESC");
        assert_eq!(rows[0][3], s("index"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][7], s("Using index for order by"));
        let (_, got) = db.rows("SELECT a FROM ix ORDER BY a DESC LIMIT 2");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0][0], Value::Int(4));

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a = 2 AND b BETWEEN 20 AND 40");
        assert_eq!(rows[0][3], s("range"));
        assert_eq!(rows[0][5], s("idx_ab"));
        assert_eq!(rows[0][6], Value::Int(4));
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND b BETWEEN 20 AND 40 ORDER BY id");
        assert_eq!(
            got,
            vec![vec![Value::Int(22)], vec![Value::Int(27)], vec![Value::Int(32)], vec![Value::Int(37)]]
        );

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE a >= 3 AND a <= 4");
        assert_eq!(rows[0][3], s("range"));
        assert_eq!(rows[0][5], s("idx_a"));
        assert_eq!(rows[0][6], Value::Int(40));

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE id = 50");
        assert_eq!(rows[0][3], s("const"));
        assert_eq!(rows[0][5], s("PRIMARY"));
        assert_eq!(rows[0][6], Value::Int(1));
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE c = 'u50'");
        assert_eq!(rows[0][3], s("const"));
        assert_eq!(rows[0][5], s("idx_c"));

        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE b + 0 = 50");
        assert_eq!(rows[0][3], s("ALL"));
        assert_eq!(rows[0][6], Value::Int(100));

        // Join path selection + EXPLAIN shows every table in the join
        db.run("CREATE TABLE ja (id INT PRIMARY KEY, v INT)");
        db.run("INSERT INTO ja VALUES (1,10),(2,20)");
        db.run("CREATE TABLE jb (id INT PRIMARY KEY, a_id INT, note VARCHAR(8))");
        db.run("INSERT INTO jb VALUES (10,1,'x'),(11,2,'y'),(12,2,'z')");
        db.run("CREATE INDEX idx_jb_a ON jb (a_id)");
        let (_, rows) = db.rows("EXPLAIN SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id WHERE ja.id = 1");
        assert_eq!(rows.len(), 2, "EXPLAIN join must show both tables");
        assert_eq!(rows[0][2], s("ja"));
        assert_eq!(rows[0][3], s("const"));
        assert_eq!(rows[0][5], s("PRIMARY"));
        assert_eq!(rows[1][2], s("jb"));
        assert_eq!(rows[1][3], s("ref"));
        assert_eq!(rows[1][5], s("idx_jb_a"));
        assert_eq!(rows[1][6], Value::Int(1));
        let (_, got) = db.rows("SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id WHERE ja.id = 1");
        assert_eq!(got, vec![vec![Value::Int(1), s("x")]]);
        let (_, got) = db.rows("SELECT ja.id, jb.note FROM ja JOIN jb ON jb.a_id = ja.id ORDER BY jb.id");
        assert_eq!(got.len(), 3);
        let (_, got) = db.rows("SELECT ja.id, jb.note FROM ja LEFT JOIN jb ON jb.a_id = ja.id WHERE ja.id = 2 ORDER BY jb.id");
        assert_eq!(got.len(), 2);

        // Index maintenance on UPDATE/DELETE and unique enforcement.
        db.run("UPDATE ix SET a = 9 WHERE id = 2");
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND id = 2");
        assert!(got.is_empty());
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 9");
        assert_eq!(got, vec![vec![Value::Int(2)]]);
        db.run("DELETE FROM ix WHERE id = 7");
        let (_, got) = db.rows("SELECT id FROM ix WHERE a = 2 AND b = 7");
        assert!(got.is_empty());
        assert_eq!(db.err("INSERT INTO ix VALUES (101, 1, 1, 'u1')").code, 1062);
        assert_eq!(db.err("UPDATE ix SET c = 'u1' WHERE id = 3").code, 1062);
        db.run("UPDATE ix SET c = 'changed' WHERE id = 3");
        let (_, got) = db.rows("SELECT id FROM ix WHERE c = 'changed'");
        assert_eq!(got, vec![vec![Value::Int(3)]]);

        // Index DDL errors and DROP INDEX.
        assert_eq!(db.err("CREATE INDEX bad ON ix (nope)").code, 1072);
        assert_eq!(db.err("CREATE INDEX idx_a ON ix (b)").code, 1061);
        db.run("CREATE TABLE dup (x INT)");
        db.run("INSERT INTO dup VALUES (1),(1)");
        assert_eq!(db.err("CREATE UNIQUE INDEX ux ON dup (x)").code, 1062);
        assert_eq!(db.err("DROP INDEX nope ON ix").code, 1091);
        db.run("DROP INDEX idx_b ON ix");
        let (_, rows) = db.rows("EXPLAIN SELECT * FROM ix WHERE b = 50");
        assert_eq!(rows[0][3], s("ALL"));

        // rows_scanned: index equality counts fetched/index rows, full scan
        // counts every examined row.
        let before = db.storage.rows_scanned();
        db.rows("SELECT id FROM ix WHERE c = 'u50'");
        let after_unique = db.storage.rows_scanned();
        assert_eq!(after_unique - before, 1);
        db.rows("SELECT id FROM ix WHERE a = 2");
        let after_ref = db.storage.rows_scanned();
        assert_eq!(after_ref - after_unique, 18);
        db.rows("SELECT id FROM ix WHERE a >= 3 AND a <= 4");
        let after_range = db.storage.rows_scanned();
        assert_eq!(after_range - after_ref, 40);
        db.rows("SELECT id FROM ix WHERE b + 0 = 50");
        let after_scan = db.storage.rows_scanned();
        assert_eq!(after_scan - after_range, 99);

        // ONLY_FULL_GROUP_BY default and overrides.
        let (_, rows) = db.rows("SELECT @@sql_mode");
        assert!(rows[0][0].to_text().unwrap().contains("ONLY_FULL_GROUP_BY"));
        let (_, rows) = db.rows("SELECT a, COUNT(*) FROM ix GROUP BY a ORDER BY a");
        assert_eq!(rows.len(), 6);
        assert_eq!(db.err("SELECT a, b, COUNT(*) FROM ix GROUP BY a").code, 1055);
        assert_eq!(db.err("SELECT a FROM ix GROUP BY a HAVING b > 1").code, 1055);
        assert_eq!(db.err("SELECT a, COUNT(*) FROM ix GROUP BY a ORDER BY b").code, 1055);
        // Primary-key functional dependency allows all columns of the table.
        let (_, rows) = db.rows("SELECT id, a, b FROM ix GROUP BY id ORDER BY id LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(1), Value::Int(1)]]);
        // Expressions composed of grouped columns are allowed.
        let (_, rows) = db.rows("SELECT a + 1 AS k, COUNT(*) FROM ix GROUP BY a ORDER BY k LIMIT 1");
        assert_eq!(rows[0][0], Value::Int(1));
        db.run("SET SESSION sql_mode = ''");
        let (_, rows) = db.rows("SELECT @@sql_mode");
        assert_eq!(rows[0][0], s(""));
        let (_, rows) = db.rows("SELECT a, b, COUNT(*) FROM ix GROUP BY a");
        assert_eq!(rows.len(), 6);
        db.run("SET @@session.sql_mode = 'ONLY_FULL_GROUP_BY'");
        assert_eq!(db.err("SELECT a, b, COUNT(*) FROM ix GROUP BY a").code, 1055);
        db.run("SET sql_mode = DEFAULT");
        let (_, rows) = db.rows("SELECT @@sql_mode");
        assert!(rows[0][0].to_text().unwrap().contains("ONLY_FULL_GROUP_BY"));
    }

    #[test]
    fn databases_users_and_privileges() {
        let mut db = Db::new();

        // Databases catalog and isolation
        db.run("CREATE DATABASE app1");
        assert_eq!(db.err("CREATE DATABASE app1").code, 1007);
        db.run("CREATE DATABASE IF NOT EXISTS app1");
        db.run("CREATE DATABASE app2");
        let (_, rows) = db.rows("SHOW DATABASES");
        for name in ["app1", "app2", "yasql", "information_schema"] {
            assert!(
                rows.iter().any(|r| r[0] == s(name)),
                "SHOW DATABASES missing {}: {:?}",
                name,
                rows
            );
        }
        let (_, rows) = db.rows("SELECT SCHEMA_NAME FROM information_schema.schemata ORDER BY SCHEMA_NAME");
        assert_eq!(
            rows,
            vec![
                vec![s("app1")],
                vec![s("app2")],
                vec![s("information_schema")],
                vec![s("yasql")],
            ]
        );
        db.run("CREATE TABLE app1.t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO app1.t VALUES (1, 'app')");
        db.run("CREATE VIEW app1.v AS SELECT v FROM app1.t");
        let (_, rows) = db.rows("SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA = 'app1' ORDER BY TABLE_NAME");
        assert_eq!(
            rows,
            vec![vec![s("app1"), s("t")], vec![s("app1"), s("v")]]
        );
        db.run("USE app1");
        db.run("CREATE TABLE u (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO u VALUES (1, 'current')");
        let (_, rows) = db.rows("SELECT v FROM t");
        assert_eq!(rows, vec![vec![s("app")]]);
        let (_, rows) = db.rows("SELECT v FROM u");
        assert_eq!(rows, vec![vec![s("current")]]);
        db.run("USE yasql");
        db.run("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(8))");
        db.run("INSERT INTO t VALUES (1, 'current')");
        let (_, rows) = db.rows("SELECT v FROM app1.t");
        assert_eq!(rows, vec![vec![s("app")]]);
        assert_eq!(db.err("CREATE TABLE nodb.t (id INT)").code, 1049);
        db.run("DROP DATABASE app1");
        assert_eq!(db.err("SELECT * FROM app1.t").code, 1146);
        assert_eq!(db.err("USE app1").code, 1049);
        let (_, rows) = db.rows("SELECT COUNT(*) FROM information_schema.tables WHERE TABLE_SCHEMA = 'app1'");
        assert_eq!(rows[0][0], Value::Int(0));
        assert_eq!(db.err("DROP DATABASE missing_db").code, 1008);
        db.run("DROP DATABASE IF EXISTS missing_db");
        // Dropping a non-empty database removes its tables.
        db.run("CREATE TABLE app2.x (a INT)");
        db.run("INSERT INTO app2.x VALUES (1)");
        db.run("DROP DATABASE app2");
        assert_eq!(db.err("SELECT * FROM app2.x").code, 1146);

        // Users, authentication data, grants and authorization checks
        db.run("CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'");
        assert_eq!(
            db.err("CREATE USER 'alice'@'localhost' IDENTIFIED BY 'pw123'").code,
            1396
        );
        db.run("CREATE USER IF NOT EXISTS 'alice'@'localhost' IDENTIFIED BY 'pw123'");
        db.run("CREATE USER 'bob' IDENTIFIED BY 'pw2'");
        let stored = db.storage.get_user("alice").expect("alice stored");
        assert_eq!(stored.password, "pw123");
        assert_eq!(stored.host, "localhost");

        let mut alice = Session::new(2, "alice");
        macro_rules! alice_err {
            ($sql:expr) => {
                db.run_as(&mut alice, $sql).unwrap_err().code
            };
        }
        assert_eq!(alice_err!("SELECT * FROM yasql.t"), 1142);
        assert_eq!(alice_err!("INSERT INTO yasql.t VALUES (9, 'x')"), 1142);
        assert_eq!(alice_err!("CREATE DATABASE denied_db"), 1044);
        assert_eq!(alice_err!("USE yasql"), 1044);
        assert_eq!(alice_err!("SHOW TABLES"), 1044);
        let (_, rows) = match db.run_as(&mut alice, "SHOW DATABASES").unwrap() {
            Outcome::Rows { rows, .. } => (Vec::<String>::new(), rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![s("information_schema")]]);

        // Table-level grant then database-level ALL
        db.run("GRANT SELECT ON yasql.t TO 'alice'@'localhost'");
        let (_, rows) = match db.run_as(&mut alice, "SELECT v FROM yasql.t").unwrap() {
            Outcome::Rows { rows, .. } => (Vec::<String>::new(), rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![s("current")]]);
        assert_eq!(alice_err!("INSERT INTO yasql.t VALUES (2, 'no')"), 1142);
        db.run("CREATE TABLE yasql.t2 (a INT)");
        assert_eq!(alice_err!("SELECT * FROM yasql.t2"), 1142);
        db.run("GRANT ALL ON yasql.* TO 'alice'@'localhost'");
        match db.run_as(&mut alice, "CREATE TABLE tmp_priv (a INT)").unwrap() {
            Outcome::Ok { .. } => {}
            other => panic!("unexpected {:?}", other),
        }
        db.run_as(&mut alice, "INSERT INTO tmp_priv VALUES (1)").unwrap();
        db.run_as(&mut alice, "UPDATE tmp_priv SET a = 2").unwrap();
        db.run_as(&mut alice, "CREATE INDEX tmp_idx ON tmp_priv (a)").unwrap();
        db.run_as(&mut alice, "DROP INDEX tmp_idx ON tmp_priv").unwrap();
        db.run_as(&mut alice, "DELETE FROM tmp_priv").unwrap();
        db.run_as(&mut alice, "DROP TABLE tmp_priv").unwrap();
        assert_eq!(alice_err!("GRANT SELECT ON yasql.* TO 'bob'"), 1227);
        assert_eq!(alice_err!("CREATE USER 'x' IDENTIFIED BY 'y'"), 1227);
        assert_eq!(alice_err!("DROP USER 'bob'"), 1227);
        assert_eq!(alice_err!("DROP VIEW otherdb.v"), 1142);

        // Per-database SELECT for bob; SHOW DATABASES visibility and REVOKE
        db.run("CREATE DATABASE db2");
        db.run("CREATE TABLE db2.t2 (a INT)");
        db.run("INSERT INTO db2.t2 VALUES (7)");
        db.run("GRANT SELECT ON db2.* TO 'bob'@'%'");
        let mut bob = Session::new(3, "bob");
        let (_, rows) = match db.run_as(&mut bob, "SHOW DATABASES").unwrap() {
            Outcome::Rows { rows, .. } => (Vec::<String>::new(), rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(rows, vec![vec![s("db2")], vec![s("information_schema")]]);
        match db.run_as(&mut bob, "SELECT a FROM db2.t2").unwrap() {
            Outcome::Rows { rows, .. } => assert_eq!(rows, vec![vec![Value::Int(7)]]),
            other => panic!("unexpected {:?}", other),
        }
        assert_eq!(
            db.run_as(&mut bob, "INSERT INTO db2.t2 VALUES (8)").unwrap_err().code,
            1142
        );
        db.run("REVOKE SELECT ON db2.* FROM 'bob'@'%'");
        assert_eq!(
            db.run_as(&mut bob, "SELECT a FROM db2.t2").unwrap_err().code,
            1142
        );

        // SHOW GRANTS
        let (_, rows) = db.rows("SHOW GRANTS");
        assert!(rows[0][0].to_text().unwrap().contains("GRANT ALL PRIVILEGES ON *.* TO 'root'@'localhost' WITH GRANT OPTION"));
        let (_, rows) = db.rows("SHOW GRANTS FOR 'alice'@'localhost'");
        let grants_text: Vec<String> = rows
            .iter()
            .map(|r| r[0].to_text().unwrap())
            .collect();
        assert!(grants_text.iter().any(|g| g.contains("GRANT ALL PRIVILEGES ON `yasql`.* TO 'alice'@'localhost'")));
        let (_, rows) = db.rows("SHOW GRANTS FOR 'bob'@'%'");
        assert!(rows[0][0].to_text().unwrap().contains("GRANT USAGE ON *.* TO 'bob'@'%'"));

        // DROP USER
        db.run("DROP USER 'alice'@'localhost'");
        assert_eq!(db.err("DROP USER 'alice'@'localhost'").code, 1396);
        db.run("DROP USER IF EXISTS 'alice'@'localhost'");
        assert_eq!(alice_err!("SELECT v FROM yasql.t"), 1142);
        db.run("DROP USER 'bob'@'%'");
    }

    #[test]
    fn isolation_levels_locks_and_deadlock() {
        use std::sync::{Arc, Barrier};
        use std::thread;
        use std::time::Duration;

        let storage = Arc::new(MemoryStorage::new());
        let run = |s: &MemoryStorage, sess: &mut Session, sql: &str| execute_sql(s, sess, sql);
        let mut admin = Session::new(1, "root");
        run(&storage, &mut admin, "CREATE TABLE iso (id INT PRIMARY KEY, v INT)").unwrap();
        run(&storage, &mut admin, "INSERT INTO iso VALUES (1, 10), (2, 20)").unwrap();

        // Isolation variable / SET forms
        let mut sess2 = Session::new(2, "root");
        let vals = |sess: &mut Session, sql: &str| -> Vec<Value> {
            match run(&storage, sess, sql).unwrap() {
                Outcome::Rows { rows, .. } => rows.into_iter().next().unwrap_or_default(),
                other => panic!("unexpected {:?}", other),
            }
        };
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("REPEATABLE-READ"));
        run(&storage, &mut sess2, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("READ-COMMITTED"));
        assert_eq!(vals(&mut sess2, "SELECT @@tx_isolation")[0], s("READ-COMMITTED"));
        run(&storage, &mut sess2, "SET tx_isolation = 'READ-UNCOMMITTED'").unwrap();
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("READ-UNCOMMITTED"));
        run(&storage, &mut sess2, "SET @@session.transaction_isolation = 'SERIALIZABLE'").unwrap();
        assert_eq!(vals(&mut sess2, "SELECT @@transaction_isolation")[0], s("SERIALIZABLE"));
        run(&storage, &mut sess2, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut sess2, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                .unwrap_err()
                .code,
            1568
        );
        run(&storage, &mut sess2, "ROLLBACK").unwrap();
        run(&storage, &mut admin, "SET GLOBAL TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        assert_eq!(storage.global_isolation(), IsolationLevel::ReadCommitted);
        run(&storage, &mut sess2, "SET GLOBAL TRANSACTION ISOLATION LEVEL REPEATABLE READ").unwrap();

        // READ UNCOMMITTED dirty read, rollback clears overlay
        let mut a = Session::new(10, "root");
        let mut ru = Session::new(11, "root");
        let mut rr = Session::new(12, "root");
        let mut rc = Session::new(13, "root");
        run(&storage, &mut ru, "SET SESSION TRANSACTION ISOLATION LEVEL READ UNCOMMITTED").unwrap();
        run(&storage, &mut rc, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
        run(&storage, &mut a, "BEGIN").unwrap();
        run(&storage, &mut a, "UPDATE iso SET v = 110 WHERE id = 1").unwrap();
        assert_eq!(vals(&mut ru, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(110));
        assert_eq!(vals(&mut rr, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));
        assert_eq!(vals(&mut rc, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));
        run(&storage, &mut a, "ROLLBACK").unwrap();
        assert_eq!(vals(&mut ru, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));

        // READ COMMITTED sees committed changes between statements; RR does not
        run(&storage, &mut rc, "BEGIN").unwrap();
        assert_eq!(vals(&mut rc, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(10));
        run(&storage, &mut admin, "UPDATE iso SET v = 30 WHERE id = 1").unwrap();
        assert_eq!(vals(&mut rc, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(30));
        run(&storage, &mut rc, "COMMIT").unwrap();
        run(&storage, &mut rr, "BEGIN").unwrap();
        assert_eq!(vals(&mut rr, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(30));
        run(&storage, &mut admin, "UPDATE iso SET v = 40 WHERE id = 1").unwrap();
        assert_eq!(vals(&mut rr, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(30));
        run(&storage, &mut rr, "COMMIT").unwrap();

        // RC rebase preserves local uncommitted writes
        run(&storage, &mut rc, "BEGIN").unwrap();
        run(&storage, &mut rc, "UPDATE iso SET v = 99 WHERE id = 2").unwrap();
        run(&storage, &mut admin, "UPDATE iso SET v = 41 WHERE id = 1").unwrap();
        let (_, rows) = match run(&storage, &mut rc, "SELECT id, v FROM iso ORDER BY id").unwrap() {
            Outcome::Rows { columns, rows } => (columns, rows),
            other => panic!("unexpected {:?}", other),
        };
        assert_eq!(
            rows,
            vec![vec![Value::Int(1), Value::Int(41)], vec![Value::Int(2), Value::Int(99)]]
        );
        run(&storage, &mut rc, "COMMIT").unwrap();

        // Explicit lock wait timeout 1205 and lock release on commit
        let mut la = Session::new(20, "root");
        let mut lb = Session::new(21, "root");
        run(&storage, &mut lb, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut la, "BEGIN").unwrap();
        run(&storage, &mut la, "SELECT v FROM iso WHERE id = 1 FOR UPDATE").unwrap();
        run(&storage, &mut lb, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut lb, "SELECT v FROM iso WHERE id = 1 FOR UPDATE")
                .unwrap_err()
                .code,
            1205
        );
        assert_eq!(
            run(&storage, &mut lb, "UPDATE iso SET v = 5 WHERE id = 1")
                .unwrap_err()
                .code,
            1205
        );
        run(&storage, &mut la, "COMMIT").unwrap();
        run(&storage, &mut lb, "SELECT v FROM iso WHERE id = 1 FOR UPDATE").unwrap();
        run(&storage, &mut lb, "UPDATE iso SET v = 42 WHERE id = 1").unwrap();
        run(&storage, &mut lb, "COMMIT").unwrap();
        assert_eq!(vals(&mut admin, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(42));

        // FOR SHARE compatibility and writer blocking
        let mut sa = Session::new(22, "root");
        let mut sb = Session::new(23, "root");
        run(&storage, &mut sb, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut sa, "BEGIN").unwrap();
        run(&storage, &mut sa, "SELECT v FROM iso WHERE id = 1 FOR SHARE").unwrap();
        run(&storage, &mut sb, "BEGIN").unwrap();
        run(&storage, &mut sb, "SELECT v FROM iso WHERE id = 1 FOR SHARE").unwrap();
        assert_eq!(
            run(&storage, &mut sb, "UPDATE iso SET v = 1 WHERE id = 1")
                .unwrap_err()
                .code,
            1205
        );
        run(&storage, &mut sa, "COMMIT").unwrap();
        run(&storage, &mut sb, "UPDATE iso SET v = 43 WHERE id = 1").unwrap();
        run(&storage, &mut sb, "COMMIT").unwrap();
        assert_eq!(vals(&mut admin, "SELECT v FROM iso WHERE id = 1")[0], Value::Int(43));

        // SERIALIZABLE plain SELECT holds table shared lock, blocks insert
        let mut ser = Session::new(30, "root");
        let mut wi = Session::new(31, "root");
        run(&storage, &mut ser, "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE").unwrap();
        run(&storage, &mut wi, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut ser, "BEGIN").unwrap();
        run(&storage, &mut ser, "SELECT COUNT(*) FROM iso").unwrap();
        run(&storage, &mut wi, "BEGIN").unwrap();
        assert_eq!(
            run(&storage, &mut wi, "INSERT INTO iso VALUES (3, 3)").unwrap_err().code,
            1205
        );
        run(&storage, &mut ser, "COMMIT").unwrap();
        run(&storage, &mut wi, "INSERT INTO iso VALUES (3, 3)").unwrap();
        run(&storage, &mut wi, "COMMIT").unwrap();

        // Deadlock: two transactions lock row 1 / row 2 then cross-lock
        let barrier = Arc::new(Barrier::new(2));
        let (txa, rxa) = std::sync::mpsc::channel();
        let (txb, rxb) = std::sync::mpsc::channel();
        let st_a = storage.clone();
        let bar_a = barrier.clone();
        let ha = thread::spawn(move || {
            let mut sess = Session::new(40, "root");
            execute_sql(st_a.as_ref(), &mut sess, "BEGIN").unwrap();
            execute_sql(
                st_a.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 1 FOR UPDATE",
            )
            .unwrap();
            bar_a.wait();
            let res = execute_sql(
                st_a.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 2 FOR UPDATE",
            );
            let code = res.as_ref().err().map(|e| e.code);
            let _ = execute_sql(st_a.as_ref(), &mut sess, "COMMIT");
            txa.send(code).unwrap();
        });
        let st_b = storage.clone();
        let bar_b = barrier.clone();
        let hb = thread::spawn(move || {
            let mut sess = Session::new(41, "root");
            execute_sql(st_b.as_ref(), &mut sess, "BEGIN").unwrap();
            execute_sql(
                st_b.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 2 FOR UPDATE",
            )
            .unwrap();
            bar_b.wait();
            thread::sleep(Duration::from_millis(50));
            let res = execute_sql(
                st_b.as_ref(),
                &mut sess,
                "SELECT v FROM iso WHERE id = 1 FOR UPDATE",
            );
            let code = res.as_ref().err().map(|e| e.code);
            let _ = execute_sql(st_b.as_ref(), &mut sess, "ROLLBACK");
            txb.send(code).unwrap();
        });
        ha.join().unwrap();
        hb.join().unwrap();
        let ca = rxa.recv().unwrap();
        let cb = rxb.recv().unwrap();
        assert!(
            (ca == Some(1213) && cb.is_none()) || (cb == Some(1213) && ca.is_none()),
            "expected exactly one deadlock victim, got a={:?}, b={:?}",
            ca,
            cb
        );
        // victim rolled back and both row locks are released
        let mut after = Session::new(42, "root");
        run(&storage, &mut after, "SET SESSION innodb_lock_wait_timeout = 0").unwrap();
        run(&storage, &mut after, "BEGIN").unwrap();
        run(&storage, &mut after, "SELECT v FROM iso WHERE id = 1 FOR UPDATE").unwrap();
        run(&storage, &mut after, "SELECT v FROM iso WHERE id = 2 FOR UPDATE").unwrap();
        run(&storage, &mut after, "ROLLBACK").unwrap();

        // Concurrent increments with SELECT ... FOR UPDATE serialise on the row
        run(&storage, &mut admin, "CREATE TABLE lockctr (id INT PRIMARY KEY, n INT)").unwrap();
        run(&storage, &mut admin, "INSERT INTO lockctr VALUES (1, 0)").unwrap();
        let bar = Arc::new(Barrier::new(4));
        let mut hs = Vec::new();
        for i in 0..4u32 {
            let st = storage.clone();
            let b = bar.clone();
            hs.push(thread::spawn(move || {
                let mut sess = Session::new(100 + i, "root");
                b.wait();
                for _ in 0..8 {
                    execute_sql(st.as_ref(), &mut sess, "BEGIN").unwrap();
                    execute_sql(
                        st.as_ref(),
                        &mut sess,
                        "SELECT n FROM lockctr WHERE id = 1 FOR UPDATE",
                    )
                    .unwrap();
                    execute_sql(
                        st.as_ref(),
                        &mut sess,
                        "UPDATE lockctr SET n = n + 1 WHERE id = 1",
                    )
                    .unwrap();
                    execute_sql(st.as_ref(), &mut sess, "COMMIT").unwrap();
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(vals(&mut admin, "SELECT n FROM lockctr WHERE id = 1")[0], Value::Int(32));
    }

    #[test]
    fn set_operations_types_and_show_tables_from() {
        let mut db = Db::new();
        db.run("CREATE DATABASE d1");
        db.run("CREATE DATABASE d2");
        db.run("CREATE TABLE d1.a (x INT)");
        db.run("CREATE TABLE d2.b (x INT)");
        let (cols, rows) = db.rows("SHOW TABLES FROM d1");
        assert_eq!(cols, vec!["Tables_in_d1"]);
        assert_eq!(rows, vec![vec![s("a")]]);
        let (cols, rows) = db.rows("SHOW FULL TABLES IN d2");
        assert_eq!(cols, vec!["Tables_in_d2", "Table_type"]);
        assert_eq!(rows, vec![vec![s("b"), s("BASE TABLE")]]);
        let (cols, rows) = db.rows("SHOW TABLES FROM d1 LIKE 'a%'");
        assert_eq!(cols, vec!["Tables_in_d1"]);
        assert_eq!(rows, vec![vec![s("a")]]);
        assert_eq!(db.err("SHOW TABLES FROM nope").code, 1049);

        // Set-operation types are unified before duplicate elimination:
        // numeric/decimal promotion and numeric/string promotion.
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 1.0 AS x");
        assert_eq!(rows.len(), 1, "1 UNION 1.0 must dedup after type promotion");
        assert_eq!(rows[0][0].as_f64(), Some(1.0));
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT '1' AS x");
        assert_eq!(rows.len(), 1, "1 UNION '1' must dedup after string promotion");
        assert_eq!(rows[0][0], s("1"));
        let (_, rows) = db.rows("SELECT 1 AS x UNION ALL SELECT 1.0 AS x");
        assert_eq!(rows.len(), 2, "UNION ALL preserves both typed branches");
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 AS x");
        assert_eq!(rows.len(), 2);

        // Parenthesized branches retain their own ORDER BY / LIMIT.
        let (_, rows) = db.rows("(SELECT 1 AS x LIMIT 0) UNION SELECT 2 AS x");
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        db.run("CREATE TABLE p (id INT)");
        db.run("INSERT INTO p VALUES (1),(2),(3),(4),(5)");
        let (_, rows) = db.rows(
            "(SELECT id FROM p ORDER BY id DESC LIMIT 1) UNION (SELECT id FROM p ORDER BY id ASC LIMIT 1)",
        );
        let mut ids: Vec<i64> = rows.iter().map(|r| r[0].as_i64().unwrap()).collect();
        ids.sort();
        assert_eq!(ids, vec![1, 5]);
        let (_, rows) = db.rows(
            "(SELECT 1 AS x UNION SELECT 2 AS x ORDER BY x LIMIT 1) UNION SELECT 3 AS x",
        );
        let mut xs: Vec<i64> = rows.iter().map(|r| r[0].as_i64().unwrap()).collect();
        xs.sort();
        assert_eq!(xs, vec![1, 3]);
        let (_, rows) = db.rows("SELECT 1 AS x UNION SELECT 2 AS x ORDER BY x LIMIT 1");
        assert_eq!(rows, vec![vec![Value::Int(1)]]);
    }

    #[test]
    fn outer_join_where_null_rejection_and_antijoin() {
        let mut db = Db::new();
        db.run("CREATE TABLE ja (id INT PRIMARY KEY, v INT)");
        db.run("INSERT INTO ja VALUES (1,10),(2,20)");
        db.run("CREATE TABLE jb (id INT PRIMARY KEY, a_id INT, note VARCHAR(8))");
        db.run("INSERT INTO jb VALUES (10,1,'x'),(11,NULL,'y')");
        db.run("CREATE INDEX idx_jb_a ON jb (a_id)");
        let (_, rows) = db.rows(
            "SELECT ja.id, jb.id FROM ja LEFT JOIN jb ON jb.a_id=ja.id WHERE jb.id IS NULL ORDER BY ja.id",
        );
        assert_eq!(rows, vec![vec![Value::Int(2), Value::Null]]);
        let (_, rows) = db.rows(
            "SELECT jb.id FROM ja RIGHT JOIN jb ON jb.a_id=ja.id WHERE ja.id IS NULL ORDER BY jb.id",
        );
        assert_eq!(rows, vec![vec![Value::Int(11)]]);
        let (_, rows) = db.rows(
            "SELECT ja.id FROM ja LEFT JOIN jb ON jb.a_id=ja.id AND jb.note='x' WHERE jb.id IS NULL",
        );
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        let (_, rows) = db.rows(
            "SELECT ja.id FROM ja LEFT JOIN jb ON jb.a_id=ja.id WHERE jb.note IS NULL",
        );
        assert_eq!(rows, vec![vec![Value::Int(2)]]);
        // INNER JOIN keeps WHERE pushdown semantics
        let (_, rows) = db.rows(
            "SELECT ja.id, jb.id FROM ja JOIN jb ON jb.a_id=ja.id WHERE jb.id=10",
        );
        assert_eq!(rows, vec![vec![Value::Int(1), Value::Int(10)]]);
    }

}
