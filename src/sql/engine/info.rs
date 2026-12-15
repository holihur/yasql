use super::*;

/// Split `schema.table` (the storage layer is still single-schema, so only
/// `information_schema` is treated specially).
pub(crate) fn split_table(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((schema, table)) => (Some(schema), table),
        None => (None, name),
    }
}

pub(crate) fn is_information_schema(schema: Option<&str>) -> bool {
    schema
        .map(|s| s.eq_ignore_ascii_case("information_schema"))
        .unwrap_or(false)
}

/// Minimal `information_schema` support: `tables`, `columns`, `schemata`.
pub(crate) fn information_schema_rows(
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

// -- SHOW helpers -----------------------------------------------------------

pub(crate) fn exec_show_tables(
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

pub(crate) fn exec_show_variables(like: Option<&str>, sql_mode: &str, isolation: IsolationLevel, lock_timeout_secs: u64) -> SqlResult<Outcome> {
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
