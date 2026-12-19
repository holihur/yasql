use super::*;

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
            if let Some(sub) = sel.derived.as_deref() {
                let mut dcols = prepare_stmt(storage, session, &Stmt::Select(sub.clone()))?;
                if !sel.table_alias_cols.is_empty() && sel.table_alias_cols.len() == dcols.len() {
                    for (c, n) in dcols.iter_mut().zip(sel.table_alias_cols.iter()) {
                        c.name = (n.clone()).into();
                    }
                }
                let qualifier = sel.table_alias.clone().unwrap_or_else(|| "derived".to_string());
                for c in &mut dcols {
                    c.qualifier = (qualifier.clone()).into();
                }
                cols.extend(dcols);
            } else if let Some(name) = &sel.table {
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
                let qualifier_full = if sel.table_alias.is_some() {
                    qualifier.clone()
                } else if is_information_schema(schema_name) {
                    name.to_string()
                } else {
                    let mut q = name.to_string();
                    if !q.contains('.') {
                        q = format!("{}.{}", session.db_name(), q);
                    }
                    q
                };
                cols.extend(source_columns.into_iter().map(|c| {
                    let mut c = c;
                    c.qualifier = (qualifier.clone()).into();
                    c.qualifier_full = (qualifier_full.clone()).into();
                    c
                }));
            } else if let Some(vals) = &sel.values {
                let ncols = vals.first().map(|r| r.len()).unwrap_or(0);
                for i in 0..ncols {
                    cols.push(Column::new(&format!("column_{}", i), DataType::VarChar(255)));
                }
            }
            for join in &sel.joins {
                if let Some(sub) = join.derived.as_deref() {
                    let mut jcols = prepare_stmt(storage, session, &Stmt::Select(sub.clone()))?;
                    let qualifier = join.alias.clone().unwrap_or_else(|| join.table.clone());
                    for c in &mut jcols {
                        c.qualifier = (qualifier.clone()).into();
                    }
                    cols.extend(jcols);
                    continue;
                }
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
                let join_full = if join.alias.is_some() {
                    qualifier.clone()
                } else if is_information_schema(join_schema) || join.table.contains('.') {
                    join.table.clone()
                } else {
                    format!("{}.{}", session.db_name(), join.table)
                };
                cols.extend(source_columns.into_iter().map(|c| {
                    let mut c = c;
                    c.qualifier = (qualifier.clone()).into();
                    c.qualifier_full = (join_full.clone()).into();
                    c
                }));
            }
            if let Some(f) = &sel.filter {
                validate_expr(f, &cols)?;
            }
            for (name, _) in &sel.order {
                if name.starts_with("__expr:") {
                    continue;
                }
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
            let has_from = sel.table.is_some()
                || sel.derived.is_some()
                || sel.values.is_some()
                || !sel.ctes.is_empty()
                || !sel.joins.is_empty();
            plan_projection(&cols, has_from, &sel.items)?.0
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
        Stmt::ShowPlugins => vec![Column::new("Name", DataType::VarChar(64))],
        Stmt::ShowRoutineStatus { .. } => vec![Column::new("Name", DataType::VarChar(64))],
        Stmt::ShowCreateDatabase { .. } => vec![
            Column::new("Database", DataType::VarChar(64)),
            Column::new("Create Database", DataType::Text),
        ],
        Stmt::ShowTableStatus { .. } => vec![Column::new("Name", DataType::VarChar(64))],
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
        Stmt::Describe { name, .. } => {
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
    if let Some((qualifier, column)) = name.rsplit_once('.') {
        if qualifier.contains('.') {
            return cols.iter().position(|c| {
                (c.qualifier.eq_ignore_ascii_case(qualifier)
                    || c.qualifier_full.eq_ignore_ascii_case(qualifier))
                    && c.name.eq_ignore_ascii_case(column)
            });
        }
        // Prefer an exact source qualifier in this scope. If such a source
        // exists but lacks the column, do not fall through to a differently
        // qualified table in another database that shares the short name.
        if let Some(pos) = cols.iter().position(|c| {
            c.qualifier.eq_ignore_ascii_case(qualifier) && c.name.eq_ignore_ascii_case(column)
        }) {
            return Some(pos);
        }
        if cols
            .iter()
            .any(|c| c.qualifier.eq_ignore_ascii_case(qualifier))
        {
            return None;
        }
        return cols.iter().position(|c| {
            c.qualifier
                .rsplit('.')
                .next()
                .map(|t| t.eq_ignore_ascii_case(qualifier))
                .unwrap_or(false)
                && c.name.eq_ignore_ascii_case(column)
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

pub(crate) fn unknown_column(name: &str) -> MysqlError {
    MysqlError::new(
        1054,
        "42S22",
        format!("Unknown column '{}' in 'field list'", name),
    )
}

pub(crate) fn eval_bool(access: &mut dyn TableAccess, e: &Expr, cols: &[Column], row: &[Value], session: &mut Session) -> SqlResult<bool> {
    Ok(eval_expr(access, e, cols, row, session)?.truthy())
}
