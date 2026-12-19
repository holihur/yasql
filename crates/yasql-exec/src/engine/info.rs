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
            Column::new("VERSION", DataType::BigInt),
            Column::new("ROW_FORMAT", DataType::VarChar(16)),
            Column::new("TABLE_ROWS", DataType::BigInt),
            Column::new("AVG_ROW_LENGTH", DataType::BigInt),
            Column::new("DATA_LENGTH", DataType::BigInt),
            Column::new("MAX_DATA_LENGTH", DataType::BigInt),
            Column::new("INDEX_LENGTH", DataType::BigInt),
            Column::new("DATA_FREE", DataType::BigInt),
            Column::new("AUTO_INCREMENT", DataType::BigInt),
            Column::new("CREATE_TIME", DataType::DateTime),
            Column::new("UPDATE_TIME", DataType::DateTime),
            Column::new("CHECK_TIME", DataType::DateTime),
            Column::new("TABLE_COLLATION", DataType::VarChar(64)),
            Column::new("CHECKSUM", DataType::BigInt),
            Column::new("CREATE_OPTIONS", DataType::VarChar(64)),
            Column::new("TABLE_COMMENT", DataType::Text),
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
                Value::Int(10),
                Value::Str("Dynamic".to_string()),
                Value::Int(access.table_row_count(&t.name) as i64),
                Value::Int(0),
                Value::Int(16384),
                Value::Int(0),
                Value::Int(0),
                Value::Int(0),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Str(if t.collation.is_empty() { "utf8mb4_0900_bin".to_string() } else { t.collation.clone() }),
                Value::Null,
                Value::Str(String::new()),
                Value::Str(t.comment.clone()),
            ]);
        }
        const INFO_TABLES: &[&str] = &[
            "administrable_role_authorizations", "applicable_roles", "character_sets", "check_constraints",
            "collations", "collation_character_set_applicability", "columns", "columns_extensions",
            "column_privileges", "column_statistics", "enabled_roles", "engines", "events", "files",
            "innodb_buffer_page", "innodb_buffer_page_lru", "innodb_buffer_pool_stats", "innodb_cached_indexes",
            "innodb_cmp", "innodb_cmpmem", "innodb_cmpmem_reset", "innodb_cmp_per_index",
            "innodb_cmp_per_index_reset", "innodb_cmp_reset", "innodb_columns", "innodb_datafiles",
            "innodb_fields", "innodb_foreign", "innodb_foreign_cols", "innodb_ft_being_deleted",
            "innodb_ft_config", "innodb_ft_default_stopword", "innodb_ft_deleted", "innodb_ft_index_cache",
            "innodb_ft_index_table", "innodb_indexes", "innodb_metrics", "innodb_session_temp_tablespaces",
            "innodb_tables", "innodb_tablespaces", "innodb_tablespaces_brief", "innodb_tablestats",
            "innodb_temp_table_info", "innodb_trx", "innodb_virtual", "keywords", "key_column_usage",
            "optimizer_trace", "parameters", "partitions", "plugins", "processlist", "profiling",
            "referential_constraints", "resource_groups", "role_column_grants", "role_routine_grants",
            "role_table_grants", "routines", "schemata", "schemata_extensions", "schema_privileges",
            "statistics", "st_geometry_columns", "st_spatial_reference_systems", "st_units_of_measure",
            "tables", "tablespaces", "tablespaces_extensions", "tables_extensions", "table_constraints",
            "table_constraints_extensions", "table_privileges", "triggers", "user_attributes",
            "user_privileges", "views", "view_routine_usage", "view_table_usage",
        ];
        if can_see_db_name("information_schema") {
            for tname in INFO_TABLES {
                rows.push(vec![
                    Value::Str("def".to_string()),
                    Value::Str("information_schema".to_string()),
                    Value::Str((*tname).to_string()),
                    Value::Str("SYSTEM VIEW".to_string()),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Str(String::new()),
                ]);
            }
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
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Str(String::new()),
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
                    Value::Str("utf8mb4_0900_bin".to_string()),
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
                "ORDINAL_POSITION" | "CHARACTER_MAXIMUM_LENGTH" | "CHARACTER_OCTET_LENGTH"
                | "NUMERIC_PRECISION" | "NUMERIC_SCALE" | "DATETIME_PRECISION" => DataType::BigInt,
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
                let tname = if c.type_name.is_empty() {
                    c.ty.sql_name()
                } else {
                    c.type_name.to_string()
                };
                let base = tname
                    .split(['(', ' '])
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let char_len = match base.as_str() {
                    "varchar" | "char" | "varbinary" | "binary" => {
                        tname
                            .split_once('(')
                            .and_then(|(_, r)| r.split_once(')'))
                            .and_then(|(n, _)| n.parse::<i64>().ok())
                            .map(Value::Int)
                            .unwrap_or(Value::Null)
                    }
                    "text" | "mediumtext" | "longtext" | "blob" | "mediumblob" | "longblob" => {
                        Value::Int(65535)
                    }
                    "tinytext" | "tinyblob" => Value::Int(255),
                    _ => Value::Null,
                };
                let datetime_prec = if matches!(base.as_str(), "datetime" | "timestamp" | "time") {
                    let n = tname
                        .split_once('(')
                        .and_then(|(_, r)| r.split_once(')'))
                        .and_then(|(n, _)| n.trim().parse::<i64>().ok())
                        .unwrap_or(0);
                    Value::Int(n)
                } else {
                    Value::Null
                };
                let (num_prec, num_scale) = match base.as_str() {
                    "tinyint" => (Value::Int(3), Value::Int(0)),
                    "smallint" => (Value::Int(5), Value::Int(0)),
                    "mediumint" => (Value::Int(7), Value::Int(0)),
                    "int" | "integer" => (Value::Int(10), Value::Int(0)),
                    "bigint" => (Value::Int(19), Value::Int(0)),
                    "float" => (Value::Int(12), Value::Null),
                    "double" => (Value::Int(22), Value::Null),
                    "decimal" => {
                        let nums: Vec<i64> = tname
                            .split_once('(')
                            .and_then(|(_, r)| r.split_once(')'))
                            .map(|(inside, _)| {
                                inside
                                    .split(',')
                                    .filter_map(|x| x.trim().parse::<i64>().ok())
                                    .collect()
                            })
                            .unwrap_or_default();
                        (
                            Value::Int(nums.first().copied().unwrap_or(10)),
                            Value::Int(nums.get(1).copied().unwrap_or(0)),
                        )
                    }
                    _ => (Value::Null, Value::Null),
                };
                let data_type = base.clone();
                let is_string = matches!(
                    base.as_str(),
                    "varchar"
                        | "char"
                        | "text"
                        | "tinytext"
                        | "mediumtext"
                        | "longtext"
                        | "enum"
                        | "set"
                        | "json"
                );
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
                    Value::Str(c.name.to_string()),
                    Value::Int(i as i64 + 1),
                    c.default.clone().unwrap_or(Value::Null),
                    Value::Str(if c.nullable { "YES" } else { "NO" }.to_string()),
                    Value::Str(data_type),
                    char_len.clone(),
                    char_len,
                    num_prec,
                    num_scale,
                    datetime_prec,
                    if is_string {
                        Value::Str(if c.charset.is_empty() { "utf8mb4".to_string() } else { c.charset.to_string() })
                    } else {
                        Value::Null
                    },
                    if is_string {
                        Value::Str(if c.collation.is_empty() { "utf8mb4_0900_bin".to_string() } else { c.collation.to_string() })
                    } else {
                        Value::Null
                    },
                    Value::Str(tname),
                    Value::Str(key.to_string()),
                    Value::Str(if c.auto_increment {
                        "auto_increment".to_string()
                    } else {
                        String::new()
                    }),
                    Value::Str("select,insert,update,references".to_string()),
                    Value::Str(c.comment.to_string()),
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
        let columns = vec![
            Column::new("TABLE_CATALOG", DataType::VarChar(64)),
            Column::new("TABLE_SCHEMA", DataType::VarChar(64)),
            Column::new("TABLE_NAME", DataType::VarChar(64)),
            Column::new("NON_UNIQUE", DataType::BigInt),
            Column::new("INDEX_SCHEMA", DataType::VarChar(64)),
            Column::new("INDEX_NAME", DataType::VarChar(64)),
            Column::new("SEQ_IN_INDEX", DataType::BigInt),
            Column::new("COLUMN_NAME", DataType::VarChar(64)),
            Column::new("COLLATION", DataType::VarChar(1)),
            Column::new("CARDINALITY", DataType::BigInt),
            Column::new("SUB_PART", DataType::BigInt),
            Column::new("PACKED", DataType::VarChar(10)),
            Column::new("NULLABLE", DataType::VarChar(3)),
            Column::new("INDEX_TYPE", DataType::VarChar(16)),
            Column::new("COMMENT", DataType::VarChar(255)),
            Column::new("INDEX_COMMENT", DataType::VarChar(255)),
            Column::new("IS_VISIBLE", DataType::VarChar(3)),
            Column::new("EXPRESSION", DataType::VarChar(255)),
        ];
        let mut rows = Vec::new();
        let make_row = |schema_name: &str,
                        tname: &str,
                        non_unique: i64,
                        label: &str,
                        seq: usize,
                        col: &str,
                        nullable: bool,
                        idx_type: &str| -> Vec<Value> {
            vec![
                Value::Str("def".to_string()),
                Value::Str(schema_name.to_string()),
                Value::Str(tname.to_string()),
                Value::Int(non_unique),
                Value::Str(schema_name.to_string()),
                Value::Str(label.to_string()),
                Value::Int(seq as i64 + 1),
                Value::Str(col.to_string()),
                Value::Str("A".to_string()),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Str(if nullable { "YES" } else { "" }.to_string()),
                Value::Str(idx_type.to_string()),
                Value::Str(String::new()),
                Value::Str(String::new()),
                Value::Str("YES".to_string()),
                Value::Null,
            ]
        };
        for t in access.list_tables() {
            let (_, name) = split_table(&t.name);
            for (label, group) in t.constraint_groups() {
                for (seq, col) in group.iter().enumerate() {
                    let c = t.columns.get(*col);
                    let column = c.map(|c| c.name.clone()).unwrap_or_default();
                    let nullable = c.map(|c| c.nullable).unwrap_or(true);
                    rows.push(make_row(
                        &schema_name,
                        name,
                        0,
                        &label,
                        seq,
                        &column,
                        nullable,
                        "BTREE",
                    ));
                }
            }
            for idx in &t.indexes {
                for (seq, col) in idx.columns.iter().enumerate() {
                    let c = t.columns.get(*col);
                    let column = c.map(|c| c.name.clone()).unwrap_or_default();
                    let nullable = c.map(|c| c.nullable).unwrap_or(true);
                    rows.push(make_row(
                        &schema_name,
                        name,
                        if idx.unique { 0 } else { 1 },
                        &idx.name,
                        seq,
                        &column,
                        nullable,
                        "BTREE",
                    ));
                }
            }
        }
        return Some((columns, rows));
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
                        Value::Str(column.to_string()),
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
                let (cs, coll) = access.database_charset(&db);
                vec![
                    Value::Str("def".to_string()),
                    Value::Str(db),
                    Value::Str(cs),
                    Value::Str(coll),
                ]
            })
            .collect();
        return Some((columns, rows));
    }

    if schema.eq_ignore_ascii_case("character_sets") {
        let columns = vec![
            Column::new("CHARACTER_SET_NAME", DataType::VarChar(64)),
            Column::new("DEFAULT_COLLATE_NAME", DataType::VarChar(64)),
            Column::new("DESCRIPTION", DataType::VarChar(2048)),
            Column::new("MAXLEN", DataType::BigInt),
        ];
        let rows: Vec<Vec<Value>> = yasql_core::charset::CHARSETS
            .iter()
            .filter(|c| c.supported)
            .map(|c| vec![
                Value::Str(c.name.to_string()),
                Value::Str(c.default_collation.to_string()),
                Value::Str(format!("{} character set", c.name)),
                Value::Int(c.maxlen as i64),
            ])
            .collect();
        return Some((columns, rows));
    }
    if schema.eq_ignore_ascii_case("collations") {
        let columns = vec![
            Column::new("COLLATION_NAME", DataType::VarChar(64)),
            Column::new("CHARACTER_SET_NAME", DataType::VarChar(64)),
            Column::new("ID", DataType::BigInt),
            Column::new("IS_DEFAULT", DataType::VarChar(3)),
            Column::new("IS_COMPILED", DataType::VarChar(3)),
            Column::new("SORTLEN", DataType::BigInt),
            Column::new("PAD_ATTRIBUTE", DataType::VarChar(9)),
        ];
        let rows: Vec<Vec<Value>> = yasql_core::charset::COLLATIONS
            .iter()
            .map(|c| vec![
                Value::Str(c.name.to_string()),
                Value::Str(c.charset.to_string()),
                Value::Int(c.id as i64),
                Value::Str(if c.default { "Yes" } else { "" }.to_string()),
                Value::Str("Yes".to_string()),
                Value::Int(1),
                Value::Str(if c.pad_space { "PAD SPACE" } else { "NO PAD" }.to_string()),
            ])
            .collect();
        return Some((columns, rows));
    }
    if schema.eq_ignore_ascii_case("collation_character_set_applicability") {
        let columns = vec![
            Column::new("COLLATION_NAME", DataType::VarChar(64)),
            Column::new("CHARACTER_SET_NAME", DataType::VarChar(64)),
        ];
        let rows: Vec<Vec<Value>> = yasql_core::charset::COLLATIONS
            .iter()
            .map(|c| vec![Value::Str(c.name.to_string()), Value::Str(c.charset.to_string())])
            .collect();
        return Some((columns, rows));
    }
    if schema.eq_ignore_ascii_case("engines") {
        return Some((
            vec![
                Column::new("ENGINE", DataType::VarChar(64)),
                Column::new("SUPPORT", DataType::VarChar(8)),
                Column::new("COMMENT", DataType::VarChar(255)),
                Column::new("TRANSACTIONS", DataType::VarChar(3)),
                Column::new("XA", DataType::VarChar(3)),
                Column::new("SAVEPOINTS", DataType::VarChar(3)),
            ],
            vec![vec![
                Value::Str("InnoDB".to_string()),
                Value::Str("DEFAULT".to_string()),
                Value::Str("Supports transactions, row-level locking, and foreign keys".to_string()),
                Value::Str("YES".to_string()),
                Value::Str("YES".to_string()),
                Value::Str("YES".to_string()),
            ]],
        ));
    }
    const KNOWN_EMPTY: &[&str] = &[
        "column_statistics", "files", "administrable_role_authorizations", "applicable_roles",
        "column_privileges", "optimizer_trace", "partitions", "plugins", "profiling",
        "resource_groups", "role_column_grants", "role_routine_grants", "tablespaces",
        "tablespaces_extensions", "view_routine_usage", "view_table_usage", "check_constraints",
        "keywords", "parameters", "global_status", "global_variables", "session_status",
        "session_variables", "user_privileges", "schema_privileges", "table_privileges",
        "character_sets", "collation_character_set_applicability", "innodb_buffer_page",
        "innodb_buffer_page_lru", "innodb_buffer_pool_stats", "innodb_cached_indexes",
        "innodb_cmp", "innodb_cmp_reset", "innodb_cmpmem", "innodb_cmpmem_reset",
        "innodb_cmp_per_index", "innodb_cmp_per_index_reset", "innodb_columns",
        "innodb_datafiles", "innodb_fields", "innodb_foreign", "innodb_foreign_cols",
        "innodb_ft_being_deleted", "innodb_ft_config", "innodb_ft_default_stopword",
        "innodb_ft_deleted", "innodb_ft_index_cache", "innodb_ft_index_table",
        "innodb_ft_inexact_phase", "innodb_ft_pending_delete", "innodb_ft_sec_index_cache",
        "innodb_ft_sec_index_table", "innodb_ft_sec_index_table_stats", "innodb_ft_sec_index_table_stats_reset",
        "innodb_indexes", "innodb_metrics", "innodb_session_temp_tablespaces", "innodb_tables",
        "innodb_tablespaces", "innodb_tablespaces_brief", "innodb_temp_table_info",
        "innodb_trx", "innodb_undo_tablespaces", "innodb_undo_logs", "innodb_metrics_reset", "innodb_tablestats", "innodb_buffer_stats",
        "innodb_buffer_pool_stats_reset", "innodb_tablespaces_extensions", "innodb_redo_log",
        "innodb_tablespace_files", "innodb_tablespaces_files", "innodb_temptable_info",
    ];
    if KNOWN_EMPTY.iter().any(|n| schema.eq_ignore_ascii_case(n))
        || schema.to_ascii_lowercase().starts_with("innodb_")
    {
        let names = [
            "TABLE_CATALOG","TABLE_SCHEMA","TABLE_NAME","COLUMN_NAME","ORDINAL_POSITION",
            "COLUMN_DEFAULT","IS_NULLABLE","DATA_TYPE","COLUMN_TYPE","COLUMN_KEY","EXTRA",
            "PRIVILEGES","COLUMN_COMMENT","TABLE_ROWS","AVG_ROW_LENGTH","DATA_LENGTH",
            "MAX_DATA_LENGTH","INDEX_LENGTH","DATA_FREE","AUTO_INCREMENT","CREATE_TIME",
            "UPDATE_TIME","CHECK_TIME","CHECKSUM","CREATE_OPTIONS","TABLE_COMMENT","ENGINE",
            "VERSION","ROW_FORMAT","COLLATION","CONSTRAINT_SCHEMA","CONSTRAINT_NAME",
            "CHECK_CLAUSE","ENFORCED","LOGFILE_GROUP_NAME","FILE_NAME","TOTAL_EXTENTS",
            "INITIAL_SIZE","EXTENT_SIZE","EXTRA","NUMBER","LENGTH","SPECIFIED","TABLESPACE_NAME",
            "GRANTEE","PRIVILEGE_TYPE","IS_GRANTABLE","ROLE_NAME","ROLE_HOST","DEFAULT_ROLE",
            "PATH","FILTER","SERVICE","TYPE","STATUS","LIBRARY","LICENSE","VARIABLE_NAME",
            "VARIABLE_VALUE","TABLE_TYPE","EVENT_OBJECT_TABLE","NAME","TEXT","VALUE",
            "HISTOGRAM","BUCKETS","TRACE","TABLESPACE","PAGE_SIZE","COMPRESSION",
            "ROW_FORMAT","SPACE","SPACE_TYPE","FILE_FORMAT","FILE_TYPE","FREE_EXTENTS",
            "USED_EXTENTS","FILE_SIZE","ALLOCATED_SIZE","PARAMETER_NAME","ROUTINE_NAME",
        ];
        let columns = names
            .iter()
            .map(|n| Column::new(n, DataType::VarChar(255)))
            .collect();
        return Some((columns, Vec::new()));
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
        ("character_set_client", "utf8mb4".to_string()),
        ("character_set_connection", "utf8mb4".to_string()),
        ("character_set_results", "utf8mb4".to_string()),
        ("character_set_server", "utf8mb4".to_string()),
        ("character_set_database", "utf8mb4".to_string()),
        ("character_set_filesystem", "binary".to_string()),
        ("collation_connection", "utf8mb4_0900_bin".to_string()),
        ("collation_server", "utf8mb4_0900_bin".to_string()),
        ("collation_database", "utf8mb4_0900_bin".to_string()),
        ("hostname", "localhost".to_string()),
        ("init_connect", String::new()),
        ("interactive_timeout", "28800".to_string()),
        ("lower_case_table_names", "1".to_string()),
        ("max_allowed_packet", "1073741824".to_string()),
        ("port", "3306".to_string()),
        ("query_cache_size", "0".to_string()),
        ("query_cache_type", "OFF".to_string()),
        ("license", "GPL".to_string()),
        ("performance_schema", "0".to_string()),
        ("sql_mode", sql_mode.to_string()),
        ("storage_engine", "InnoDB".to_string()),
        ("system_time_zone", "SYSTEM".to_string()),
        ("time_zone", "SYSTEM".to_string()),
        ("transaction_isolation", isolation.as_mysql().to_string()),
        ("tx_isolation", isolation.as_mysql().to_string()),
        ("innodb_lock_wait_timeout", lock_timeout_secs.to_string()),
        ("version", SERVER_VERSION.to_string()),
        ("version_comment", SERVER_VERSION_COMMENT.to_string()),
        ("wait_timeout", "28800".to_string()),
        ("innodb_adaptive_hash_index", "OFF".to_string()),
        ("innodb_autoinc_lock_mode", "2".to_string()),
        ("cte_max_recursion_depth", "1000".to_string()),
        ("join_complexity_limit", "12".to_string()),
        ("delayed_insert_limit", "100".to_string()),
        ("default_table_encryption", "0".to_string()),
        ("sql_select_limit", "2147483647".to_string()),
        ("auto_increment_increment", "1".to_string()),
        ("server_id", "1".to_string()),
        ("transaction_read_only", "0".to_string()),
        ("allow_ddl_in_prepared_statements", "0".to_string()),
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
