use super::*;

/// Resolve a table schema or produce `ERROR 1146`.
pub(crate) fn require_schema(access: &dyn TableAccess, name: &str, session: &Session) -> SqlResult<TableSchema> {
    access.schema(name).ok_or_else(|| {
        MysqlError::new(
            1146,
            "42S02",
            format!("Table '{}.{}' doesn't exist", session.db_name(), name),
        )
    })
}

pub(crate) fn qualify_table_name(session: &Session, table: &str) -> String {
    if table.contains('.') {
        table.to_string()
    } else {
        format!("{}.{}", session.db_name(), table)
    }
}

pub(crate) fn fk_cols_sql(cols: &[String]) -> String {
    cols.iter()
        .map(|c| format!("`{}`", c))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn fk_child_error(child_qualified: &str, fk: &ForeignKey) -> MysqlError {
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

pub(crate) fn fk_parent_error(_parent_qualified: &str, child_qualified: &str, fk: &ForeignKey) -> MysqlError {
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

pub(crate) fn prepare_foreign_keys(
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
                .map(|c| c.name.to_string())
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
        // InnoDB allows a foreign key to reference any index whose leading
        // columns are the referenced columns in order (uniqueness is not
        // required for parent indexes). Check declared PK/UNIQUE constraints
        // and explicit CREATE INDEX definitions.
        let ref_indices: Vec<usize> = ref_columns
            .iter()
            .filter_map(|c| parent_schema.find_column(c))
            .collect();
        let key_match = ref_indices.len() == ref_columns.len()
            && parent_schema.lookup_indexes().iter().any(|(_, cols, _)| {
                if cols.len() < ref_indices.len()
                    || !cols.iter().take(ref_indices.len()).eq(ref_indices.iter())
                {
                    return false;
                }
                if let Some(idx) = parent_schema.indexes.iter().find(|ix| &ix.columns == cols) {
                    idx.prefixes
                        .iter()
                        .take(ref_indices.len())
                        .all(|p| p.is_none())
                } else {
                    true
                }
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

pub(crate) fn fk_child_key(row: &[Value], schema: &TableSchema, fk: &ForeignKey) -> Option<Vec<Value>> {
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

pub(crate) fn fk_parent_key(row: &[Value], schema: &TableSchema, ref_cols: &[String]) -> Option<Vec<Value>> {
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

pub(crate) fn fk_keys_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            !x.is_null() && !y.is_null() && cmp_values(x, y) == Some(Ordering::Equal)
        })
}

pub(crate) fn validate_rows_for_fk(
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

pub(crate) fn fk_validate_row_parents(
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

pub(crate) const FK_CASCADE_DEPTH: usize = 32;

pub(crate) fn fk_before_delete_row(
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

pub(crate) fn fk_after_update(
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_create_table(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    if_not_exists: bool,
    columns: &[Column],
    unique_names: &[Vec<String>],
    inline_indexes: &[InlineIndexDef],
    foreign_keys: &[ForeignKey],
    comment: &str,
    charset_opt: Option<&str>,
    collation_opt: Option<&str>,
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

    for c in columns {
        let tn = c.type_name.to_ascii_lowercase();
        let non_int = !matches!(c.ty, DataType::Int | DataType::BigInt)
            || tn.starts_with("bit");
        if c.auto_increment && non_int {
            return Err(MysqlError::new(
                1063,
                "42000",
                format!("Incorrect column specifier for column '{}'", c.name),
            ));
        }
    }
    for c in columns {
        if col_is_blob_text(c) && (c.primary_key || c.unique) {
            return Err(MysqlError::new(
                1170,
                "42000",
                format!(
                    "BLOB/TEXT column '{}' used in key specification without a key length",
                    c.name
                ),
            ));
        }
    }
    for c in columns {
        if let Some(d) = &c.default {
            if !c.nullable && d.is_null() {
                return Err(MysqlError::new(
                    1067,
                    "42000",
                    format!("Invalid default value for '{}'", c.name),
                ));
            }
            if matches!(c.ty, DataType::Int | DataType::BigInt) {
                let txt = d.to_text().unwrap_or_default();
                if txt.trim().is_empty() || parse_i64(&txt).is_none() {
                    return Err(MysqlError::new(
                        1067,
                        "42000",
                        format!("Invalid default value for '{}'", c.name),
                    ));
                }
                if c.type_name.to_ascii_lowercase().contains("unsigned")
                    && txt.trim_start().starts_with('-')
                {
                    return Err(MysqlError::new(
                        1067,
                        "42000",
                        format!("Invalid default value for '{}'", c.name),
                    ));
                }
            }
        }
    }
    for c in columns {
        if c.auto_increment && !matches!(c.ty, DataType::Int | DataType::BigInt) {
            return Err(MysqlError::new(
                1063,
                "42000",
                format!("Incorrect column specifier for column '{}'", c.name),
            ));
        }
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

    let mut index_defs: Vec<IndexDef> = Vec::new();
    for (iname, cols, idx_unique) in inline_indexes {
        let mut idx_cols = Vec::new();
        let mut idx_prefixes = Vec::new();
        let mut has_expr = false;
        for (c, prefix) in cols {
            if c == FUNCTIONAL_INDEX_MARKER {
                has_expr = true;
                if idx_cols.is_empty() {
                    idx_cols.push(0);
                    idx_prefixes.push(None);
                }
                continue;
            }
            let pos = find_column(columns, c).ok_or_else(|| {
                MysqlError::new(
                    1072,
                    "42000",
                    format!("Key column '{}' doesn't exist in table", c),
                )
            })?;
            validate_col_prefix(&columns[pos], *prefix, false)?;
            idx_cols.push(pos);
            idx_prefixes.push(*prefix);
        }
        if !idx_cols.is_empty() {
            index_defs.push(IndexDef {
                name: iname.clone(),
                columns: idx_cols,
                unique: *idx_unique && !has_expr,
                prefixes: idx_prefixes,
            });
        }
    }
    let auto_cols: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.auto_increment)
        .map(|(i, _)| i)
        .collect();
    if auto_cols.len() > 1 {
        return Err(MysqlError::new(
            1075,
            "42000",
            "Incorrect table definition; there can be only one auto column and it must be defined as a key",
        ));
    }
    if let Some(ai) = auto_cols.first() {
        if columns[*ai].default.is_some()
            || !(groups.iter().any(|g| g.first() == Some(ai))
                || index_defs.iter().any(|ix| ix.columns.first() == Some(ai))
                || columns[*ai].primary_key)
        {
            return Err(MysqlError::new(
                1075,
                "42000",
                "Incorrect table definition; there can be only one auto column and it must be defined as a key",
            ));
        }
    }
    let (table_charset, table_collation) = {
        let (db_cs, db_coll) = access.database_charset(session.db_name());
        let cs = charset_opt
            .and_then(yasql_core::charset::find_charset)
            .filter(|c| c.supported)
            .map(|c| c.name.to_string())
            .unwrap_or_else(|| {
                if db_cs.is_empty() { "utf8mb4".to_string() } else { db_cs.clone() }
            });
        let coll = if let Some(n) = collation_opt {
            let ci = yasql_core::charset::require_supported_collation(n)
                .map_err(|e| MysqlError::new(1273, "HY000", e.to_string()))?;
            if !ci.charset.eq_ignore_ascii_case(&cs) {
                return Err(MysqlError::new(1253, "42000", format!("COLLATION '{}' is not valid for CHARACTER SET '{}'", n, cs)));
            }
            ci.name.to_string()
        } else if charset_opt.is_none() && !db_coll.is_empty() && cs.eq_ignore_ascii_case(&db_cs) {
            db_coll.clone()
        } else {
            yasql_core::charset::find_charset(&cs)
                .map(|c| c.default_collation.to_string())
                .unwrap_or_else(|| "utf8mb4_0900_bin".to_string())
        };
        (cs, coll)
    };
    let mut columns = columns.to_vec();
    for c in &mut columns {
        let is_str = matches!(c.ty, DataType::VarChar(_) | DataType::Text);
        if is_str {
            if c.charset.is_empty() { c.charset = table_charset.clone().into(); }
            if c.collation.is_empty() { c.collation = table_collation.clone().into(); }
        }
    }
    let child_qualified = qualify_table_name(session, name);
    let mut base_schema = TableSchema::new(name, columns.clone()).with_uniques(groups.clone());
    base_schema.charset = table_charset.clone();
    base_schema.collation = table_collation.clone();
    let fks = prepare_foreign_keys(
        access,
        session,
        &base_schema,
        &child_qualified,
        foreign_keys,
        &[],
    )?;
    for fk in &fks {
        let fk_cols_idx: Vec<usize> = fk
            .columns
            .iter()
            .filter_map(|n| find_column(&columns, n))
            .collect();
        if fk_cols_idx.is_empty() {
            continue;
        }
        let already = groups.iter().any(|g| {
            g.len() >= fk_cols_idx.len() && g[..fk_cols_idx.len()] == fk_cols_idx[..]
        }) || index_defs.iter().any(|ix| {
            ix.columns.len() >= fk_cols_idx.len()
                && ix.columns[..fk_cols_idx.len()] == fk_cols_idx[..]
        });
        if !already {
            let prefix_len = fk_cols_idx.len();
            index_defs.push(IndexDef {
                name: fk.name.clone(),
                columns: fk_cols_idx,
                unique: false,
                prefixes: vec![None; prefix_len],
            });
        }
    }
    let mut final_schema = TableSchema::new(name, columns)
        .with_uniques(groups)
        .with_indexes(index_defs)
        .with_foreign_keys(fks)
        .with_comment(comment.to_string());
    final_schema.charset = table_charset;
    final_schema.collation = table_collation;
    access.create_table(final_schema)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_create_table_like(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    if_not_exists: bool,
    like: &str,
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
    let src_name = qualify_table_name(session, like);
    let src = access.schema(&src_name).ok_or_else(|| {
        MysqlError::new(
            1146,
            "42S02",
            format!("Table '{}' doesn't exist", like),
        )
    })?;
    let schema = TableSchema::new(name, src.columns.clone())
        .with_uniques(src.uniques.clone())
        .with_indexes(src.indexes.clone())
        .with_comment(src.comment.clone());
    access.create_table(schema)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_create_table_as(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    if_not_exists: bool,
    query: &SelectStmt,
) -> SqlResult<Outcome> {
    if let Some((db, _)) = name.split_once('.') {
        if !db.contains('#')
            && !db.eq_ignore_ascii_case("information_schema")
            && !access.database_exists(db)
        {
            return Err(MysqlError::new(1049, "42000", format!("Unknown database '{}'", db)));
        }
    }
    if access.schema(name).is_some() {
        if if_not_exists {
            return Ok(Outcome::ok_empty());
        }
        return Err(MysqlError::new(1050, "42S01", format!("Table '{}' already exists", name)));
    }
    let resolved = resolve_select(access, session, query, &HashMap::new())?;
    let out = exec_select_query(access, session, &resolved, &HashMap::new())?;
    let Outcome::Rows { columns, rows } = out else {
        return Err(MysqlError::new(1105, "HY000", "query did not return rows"));
    };
    if columns.is_empty() {
        return Err(MysqlError::new(1113, "42000", "A table must have at least 1 column"));
    }
    let mut cols: Vec<Column> = Vec::with_capacity(columns.len());
    for (i, c) in columns.iter().enumerate() {
        let mut nc = Column::new(&c.name, c.ty);
        nc.type_name = c.type_name.clone();
        nc.nullable = true;
        let _ = i;
        cols.push(nc);
    }
    let affected = rows.len() as u64;
    access.create_table(TableSchema::new(name, cols))?;
    if !rows.is_empty() {
        access.insert(name, rows)?;
    }
    Ok(Outcome::ok(affected, 0))
}

pub(crate) fn exec_drop_table(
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
        if access.view(name).is_some() {
            return Err(MysqlError::new(
                1146,
                "42S02",
                format!("Table '{}.{}' doesn't exist", session.db_name(), name),
            ));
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
    if fk_checks_enabled(session) {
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
    }
    access.drop_table(name)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn prefix_key_for(
    values: &[Value],
    columns: &[usize],
    prefixes: &[Option<u32>],
) -> Option<String> {
    let mut out = String::new();
    for (k, c) in columns.iter().enumerate() {
        let v = values.get(*c)?;
        if v.is_null() {
            return None;
        }
        let p = prefixes.get(k).and_then(|x| *x);
        let part = match v {
            Value::Bytes(b) => {
                let sl = match p {
                    Some(n) => &b[..(n as usize).min(b.len())],
                    None => &b[..],
                };
                format!("B:{}", sl.iter().map(|x| format!("{:02x}", x)).collect::<String>())
            }
            other => {
                let txt = other.to_text().unwrap_or_default();
                let t = match p {
                    Some(n) => txt.chars().take(n as usize).collect::<String>(),
                    None => txt,
                };
                format!("S:{}", t)
            }
        };
        out.push_str(&part);
        out.push('\u{1f}');
    }
    Some(out)
}

fn type_declared_len(type_name: &str) -> Option<u32> {
    let l = type_name.to_ascii_lowercase();
    for p in ["varchar(", "char(", "varbinary(", "binary("] {
        if let Some(rest) = l.strip_prefix(p) {
            if let Some(n) = rest.split(')').next().and_then(|x| x.trim().parse::<u32>().ok()) {
                return Some(n);
            }
        }
    }
    None
}

fn col_is_blob_text(col: &Column) -> bool {
    let tn = col.type_name.to_ascii_lowercase();
    if tn.is_empty() {
        matches!(col.ty, DataType::Blob | DataType::Text)
    } else {
        tn.contains("blob")
            || tn.contains("text")
            || tn.starts_with("json")
            || tn.starts_with("geometry")
    }
}

fn validate_col_prefix(col: &Column, prefix: Option<u32>, primary: bool) -> SqlResult<()> {
    let tn = col.type_name.to_ascii_lowercase();
    let tn_blob_text = tn.contains("blob")
        || tn.contains("text")
        || tn.starts_with("json")
        || tn.starts_with("geometry");
    let is_blob_text = if tn.is_empty() {
        matches!(col.ty, DataType::Blob | DataType::Text)
    } else {
        tn_blob_text
    };
    let is_string = matches!(col.ty, DataType::VarChar(_) | DataType::Blob | DataType::Text)
        || tn.contains("char")
        || tn.contains("binary")
        || tn.starts_with("enum")
        || tn.starts_with("set");
    match prefix {
        None => {
            if is_blob_text {
                return Err(MysqlError::new(
                    1170,
                    "42000",
                    format!("BLOB/TEXT column '{}' used in key specification without a key length", col.name),
                ));
            }
            Ok(())
        }
        Some(p) => {
            if p == 0 {
                return Err(MysqlError::new(1071, "42000", "Specified key was too long; max key length is 0 bytes"));
            }
            if is_blob_text {
                let limit = if col.type_name.to_ascii_lowercase().contains("text") { 768 } else { 3072 };
                if p > limit {
                    return Err(MysqlError::new(1071, "42000", format!("Specified key was too long; max key length is {} bytes", limit)));
                }
            }
            if !is_string || primary {
                return Err(MysqlError::new(
                    1089,
                    "HY000",
                    "Incorrect prefix key; the used key part isn't a string, the used length is longer than the key part, or the storage engine doesn't support unique prefix keys",
                ));
            }
            if !is_blob_text {
                if let Some(maxlen) = type_declared_len(&col.type_name) {
                    if p > maxlen {
                        return Err(MysqlError::new(
                            1089,
                            "HY000",
                            "Incorrect prefix key; the used key part isn't a string, the used length is longer than the key part, or the storage engine doesn't support unique prefix keys",
                        ));
                    }
                }
            }
            Ok(())
        }
    }
}

pub(crate) fn exec_alter_table(
    access: &mut dyn TableAccess,
    session: &Session,
    table: &str,
    add_foreign_keys: &[ForeignKey],
    drop_foreign_keys: &[String],
    column_ops: &[AlterColumnOp],
    table_comment: Option<&str>,
) -> SqlResult<Outcome> {
    access.touch(table)?;
    let mut schema = require_schema(&*access, table, session)?;
    for op in column_ops {
        match op {
            AlterColumnOp::Add(c) => {
                if find_column(&schema.columns, &c.name).is_some() {
                    return Err(MysqlError::new(
                        1060,
                        "42S21",
                        format!("Duplicate column name '{}'", c.name),
                    ));
                }
                let new_idx = schema.columns.len();
                schema.columns.push(c.clone());
                if c.unique {
                    schema.uniques.push(vec![new_idx]);
                }
                if c.primary_key {
                    schema.columns[new_idx].nullable = false;
                }
            }
            AlterColumnOp::RenameColumn { old, new } => {
                let pos = find_column(&schema.columns, old).ok_or_else(|| {
                    MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in '{}'", old, table),
                    )
                })?;
                if find_column(&schema.columns, new).is_some() {
                    return Err(MysqlError::new(
                        1060,
                        "42S21",
                        format!("Duplicate column name '{}'", new),
                    ));
                }
                schema.columns[pos].name = new.clone().into();
                for fk in &mut schema.foreign_keys {
                    for c in &mut fk.columns {
                        if c.eq_ignore_ascii_case(old) {
                            *c = new.clone();
                        }
                    }
                    for c in &mut fk.ref_columns {
                        if c.eq_ignore_ascii_case(old) {
                            *c = new.clone();
                        }
                    }
                }
            }
            AlterColumnOp::RenameIndex { old, new } => {
                if let Some(pos) = schema
                    .indexes
                    .iter()
                    .position(|i| i.name.eq_ignore_ascii_case(old))
                {
                    if schema
                        .indexes
                        .iter()
                        .any(|i| i.name.eq_ignore_ascii_case(new))
                    {
                        return Err(MysqlError::new(
                            1061,
                            "42000",
                            format!("Duplicate key name '{}'", new),
                        ));
                    }
                    schema.indexes[pos].name = new.clone();
                } else if let Some(pos) = schema
                    .uniques
                    .iter()
                    .position(|g| {
                        g.first()
                            .and_then(|i| schema.columns.get(*i))
                            .map(|c| c.name.eq_ignore_ascii_case(old))
                            .unwrap_or(false)
                    })
                {
                    // Inline/declared UNIQUE constraint: give it a named index.
                    let g = schema.uniques.remove(pos);
                    schema.indexes.push(IndexDef {
                        name: new.clone(),
                        columns: g.clone(),
                        unique: true,
                        prefixes: vec![None; g.len()],
                    });
                } else {
                    return Err(MysqlError::new(
                        1091,
                        "42000",
                        format!("Can't DROP '{}'; check that column/key exists", old),
                    ));
                }
            }
            AlterColumnOp::RenameTable(new_name) => {
                if new_name.eq_ignore_ascii_case(table) {
                    continue;
                }
                if access.schema(new_name).is_some() {
                    return Err(MysqlError::new(
                        1050,
                        "42S01",
                        format!("Table '{}' already exists", new_name),
                    ));
                }
                let rows = access.scan(table)?;
                let mut ns = schema.clone();
                let old_db = split_table(&schema.name).0.map(|s| s.to_string());
                ns.name = match (new_name.split_once('.'), old_db) {
                    (Some((_, _)), _) => new_name.to_string(),
                    (None, Some(db)) => format!("{}.{}", db, new_name),
                    (None, None) => new_name.to_string(),
                };
                access.create_table(ns)?;
                let row_values: Vec<Vec<Value>> = rows.into_iter().map(|r| r.values).collect();
                if !row_values.is_empty() {
                    access.insert(new_name, row_values)?;
                }
                access.drop_table(table)?;
                return Ok(Outcome::ok_empty());
            }
            AlterColumnOp::DropConstraint(name) => {
                if let Some(pos) = schema
                    .foreign_keys
                    .iter()
                    .position(|fk| fk.name.eq_ignore_ascii_case(name))
                {
                    schema.foreign_keys.remove(pos);
                } else if let Some(pos) = schema
                    .indexes
                    .iter()
                    .position(|i| i.name.eq_ignore_ascii_case(name))
                {
                    schema.indexes.remove(pos);
                } else if let Some(pos) = schema.uniques.iter().position(|g| {
                    g.first()
                        .and_then(|i| schema.columns.get(*i))
                        .map(|c| c.name.eq_ignore_ascii_case(name))
                        .unwrap_or(false)
                }) {
                    let g = schema.uniques.remove(pos);
                    if g.len() == 1 {
                        let ci = g[0];
                        if let Some(c) = schema.columns.get_mut(ci) {
                            c.unique = false;
                        }
                    }
                } else {
                    return Err(MysqlError::new(
                        1091,
                        "42000",
                        format!("Can't DROP '{}'; check that column/key exists", name),
                    ));
                }
            }
            AlterColumnOp::Drop(name) => {
                let pos = find_column(&schema.columns, name).ok_or_else(|| {
                    MysqlError::new(
                        1091,
                        "42000",
                        format!("Can't DROP '{}'; check that column/key exists", name),
                    )
                })?;
                let dropped_col = schema.columns[pos].name.clone();
                if schema.foreign_keys.iter().any(|fk| {
                    fk.columns.iter().any(|c| c.eq_ignore_ascii_case(&dropped_col))
                }) {
                    return Err(MysqlError::new(
                        1828,
                        "HY000",
                        format!("Cannot drop column '{}': needed in a foreign key constraint", dropped_col),
                    ));
                }
                let this_q = qualify_table_name(session, table);
                for t in access.all_tables() {
                    if t.name.eq_ignore_ascii_case(&this_q) {
                        continue;
                    }
                    if t.foreign_keys.iter().any(|fk| {
                        fk.ref_table.eq_ignore_ascii_case(&this_q)
                            && fk.ref_columns.iter().any(|c| c.eq_ignore_ascii_case(&dropped_col))
                    }) {
                        return Err(MysqlError::new(
                            1828,
                            "HY000",
                            format!("Cannot drop column '{}': needed in a foreign key constraint", dropped_col),
                        ));
                    }
                }
                schema.columns.remove(pos);
                schema.uniques.retain_mut(|g| {
                    if g.contains(&pos) {
                        return false;
                    }
                    for x in g.iter_mut() {
                        if *x > pos {
                            *x -= 1;
                        }
                    }
                    true
                });
                schema.indexes.retain_mut(|idx| {
                    if idx.columns.contains(&pos) {
                        return false;
                    }
                    for x in idx.columns.iter_mut() {
                        if *x > pos {
                            *x -= 1;
                        }
                    }
                    true
                });
            }
            AlterColumnOp::AddIndex { name, cols, unique } => {
                let mut idx_cols = Vec::with_capacity(cols.len());
                let mut idx_prefixes = Vec::with_capacity(cols.len());
                let mut has_expr = false;
                for (cname, prefix) in cols {
                    if cname == FUNCTIONAL_INDEX_MARKER {
                        has_expr = true;
                        if idx_cols.is_empty() {
                            idx_cols.push(0);
                            idx_prefixes.push(None);
                        }
                        continue;
                    }
                    let pos = find_column(&schema.columns, cname).ok_or_else(|| {
                        MysqlError::new(1072, "42000", format!("Key column '{}' doesn't exist in table", cname))
                    })?;
                    let col = &schema.columns[pos];
                    validate_col_prefix(col, *prefix, false)?;
                    idx_cols.push(pos);
                    idx_prefixes.push(*prefix);
                }
                if schema.indexes.iter().any(|i| i.name.eq_ignore_ascii_case(name)) {
                    return Err(MysqlError::new(1061, "42000", format!("Duplicate key name '{}'", name)));
                }
                let effective_unique = *unique && !has_expr;
                if effective_unique {
                    let rows = access.scan(table)?;
                    let mut seen: HashSet<String> = HashSet::new();
                    for row in &rows {
                        if let Some(k) = prefix_key_for(&row.values, &idx_cols, &idx_prefixes) {
                            if seen.contains(&k) {
                                return Err(yasql_storage_api::duplicate_error(table, name, &row.values, &idx_cols));
                            }
                            seen.insert(k);
                        }
                    }
                }
                schema.indexes.push(IndexDef {
                    name: name.clone(),
                    columns: idx_cols,
                    unique: effective_unique,
                    prefixes: idx_prefixes,
                });
            }
            AlterColumnOp::DropIndex(name) => {
                if let Some(pos) = schema.indexes.iter().position(|i| i.name.eq_ignore_ascii_case(name)) {
                    let idx = schema.indexes[pos].clone();
                    let idx_col_names: Vec<String> = idx
                        .columns
                        .iter()
                        .filter_map(|c| schema.columns.get(*c).map(|c| c.name.to_string()))
                        .collect();
                    let used_by_fk = schema.foreign_keys.iter().any(|fk| {
                        idx_col_names.len() >= fk.columns.len()
                            && idx_col_names[..fk.columns.len()]
                                .iter()
                                .zip(fk.columns.iter())
                                .all(|(a, b)| a.eq_ignore_ascii_case(b))
                    });
                    let this_q = qualify_table_name(session, table);
                    let used_by_child = access.all_tables().into_iter().any(|t| {
                        t.foreign_keys.iter().any(|fk| {
                            fk.ref_table.eq_ignore_ascii_case(&this_q)
                                && idx_col_names.len() >= fk.ref_columns.len()
                                && idx_col_names[..fk.ref_columns.len()]
                                    .iter()
                                    .zip(fk.ref_columns.iter())
                                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
                        })
                    });
                    if used_by_fk || used_by_child {
                        return Err(MysqlError::new(
                            1553,
                            "HY000",
                            format!("Cannot drop index '{}': needed in a foreign key constraint", name),
                        ));
                    }
                    schema.indexes.remove(pos);
                } else {
                    return Err(MysqlError::new(
                        1091,
                        "42000",
                        format!("Can't DROP '{}'; check that column/key exists", name),
                    ));
                }
            }
            AlterColumnOp::AddPrimary(cols) => {
                if schema.columns.iter().any(|c| c.primary_key) {
                    return Err(MysqlError::new(
                        1068,
                        "42000",
                        "Multiple primary key defined",
                    ));
                }
                let mut idx_cols = Vec::new();
                for (cname, prefix) in cols {
                    let pos = find_column(&schema.columns, cname).ok_or_else(|| {
                        MysqlError::new(1072, "42000", format!("Key column '{}' doesn't exist in table", cname))
                    })?;
                    validate_col_prefix(&schema.columns[pos], *prefix, true)?;
                    idx_cols.push(pos);
                }
                let rows = access.scan(table)?;
                let mut seen: HashSet<Vec<yasql_storage_api::KeyPart>> = HashSet::new();
                for row in &rows {
                    if let Some(k) = yasql_storage_api::unique_key(&row.values, &idx_cols) {
                        if seen.contains(&k) {
                            return Err(yasql_storage_api::duplicate_error(table, "PRIMARY", &row.values, &idx_cols));
                        }
                        seen.insert(k);
                    }
                }
                for i in idx_cols {
                    schema.columns[i].primary_key = true;
                    schema.columns[i].nullable = false;
                }
            }
            AlterColumnOp::DropPrimary => {
                if !schema.columns.iter().any(|c| c.primary_key) {
                    return Err(MysqlError::new(
                        1091,
                        "42000",
                        "Can't DROP 'PRIMARY'; check that column/key exists",
                    ));
                }
                for c in &mut schema.columns {
                    c.primary_key = false;
                }
            }
            AlterColumnOp::Change { old, new } => {
                let pos = find_column(&schema.columns, old).ok_or_else(|| {
                    MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in '{}'", old, table),
                    )
                })?;
                let mut nc = new.clone();
                let oldc = &schema.columns[pos];
                nc.primary_key = oldc.primary_key;
                nc.unique = oldc.unique;
                if nc.auto_increment {
                    nc.nullable = false;
                }
                schema.columns[pos] = nc;
            }
            AlterColumnOp::Modify(c) => {
                let pos = find_column(&schema.columns, &c.name).ok_or_else(|| {
                    MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in '{}'", c.name, table),
                    )
                })?;
                let old = &schema.columns[pos];
                let mut nc = c.clone();
                nc.primary_key = old.primary_key;
                nc.unique = old.unique;
                if nc.auto_increment {
                    nc.nullable = false;
                }
                if col_is_blob_text(&nc) {
                    let in_key = old.primary_key
                        || old.unique
                        || schema.uniques.iter().any(|g| g.contains(&pos))
                        || schema.indexes.iter().any(|ix| ix.columns.contains(&pos));
                    if in_key {
                        return Err(MysqlError::new(
                            1170,
                            "42000",
                            format!(
                                "BLOB/TEXT column '{}' used in key specification without a key length",
                                nc.name
                            ),
                        ));
                    }
                }
                schema.columns[pos] = nc;
            }
        }
    }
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
        for fk in &new_fks {
            let idx_cols: Vec<usize> = fk
                .columns
                .iter()
                .filter_map(|n| find_column(&schema.columns, n))
                .collect();
            if idx_cols.is_empty() {
                continue;
            }
            let already = schema.uniques.iter().any(|g| {
                g.len() >= idx_cols.len() && g[..idx_cols.len()] == idx_cols[..]
            }) || schema.indexes.iter().any(|ix| {
                ix.columns.len() >= idx_cols.len() && ix.columns[..idx_cols.len()] == idx_cols[..]
            });
            if !already {
                let n = idx_cols.len();
                schema.indexes.push(IndexDef {
                    name: fk.name.clone(),
                    columns: idx_cols,
                    unique: false,
                    prefixes: vec![None; n],
                });
            }
        }
        fks.extend(new_fks);
    }
    if let Some(c) = table_comment {
        schema.comment = c.to_string();
    }
    schema.foreign_keys = fks;
    schema.name = table.to_string();
    access.alter_table(schema)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_create_index(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    table: &str,
    columns: &[String],
    prefixes: &[Option<u32>],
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
    let mut has_expr = false;
    for c in columns {
        if c == FUNCTIONAL_INDEX_MARKER {
            has_expr = true;
            if idx_cols.is_empty() {
                idx_cols.push(0);
            }
            continue;
        }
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
    let mut new_prefixes = prefixes.to_vec();
    new_prefixes.resize(idx_cols.len(), None);
    if unique && !has_expr {
        let rows = access.scan(table)?;
        let mut seen: HashSet<String> = HashSet::new();
        for row in &rows {
            if let Some(parts) = yasql_storage_api::unique_key_for_schema_prefixed(
                &schema,
                &row.values,
                &idx_cols,
                &new_prefixes,
            ) {
                let k = format!("{:?}", parts);
                if seen.contains(&k) {
                    return Err(yasql_storage_api::duplicate_error(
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
        columns: idx_cols.clone(),
        unique: unique && !has_expr,
        prefixes: new_prefixes,
    });
    schema.name = table.to_string();
    access.alter_table(schema)?;
    Ok(Outcome::ok_empty())
}

pub(crate) fn exec_drop_index(
    access: &mut dyn TableAccess,
    session: &Session,
    name: &str,
    table: &str,
) -> SqlResult<Outcome> {
    access.touch(table)?;
    let mut schema = require_schema(&*access, table, session)?;
    if schema.indexes.iter().all(|i| !i.name.eq_ignore_ascii_case(name)) {
        // MySQL auto-names an inline/table UNIQUE constraint after its first
        // column (or the explicit constraint name when one was stored). yasql
        // stores these in `schema.uniques` rather than `schema.indexes`, but
        // `DROP INDEX col ON table` must still resolve them.
        let group_pos = schema.uniques.iter().position(|g| {
            g.first()
                .and_then(|i| schema.columns.get(*i))
                .map(|c| c.name.eq_ignore_ascii_case(name))
                .unwrap_or(false)
                || (g.len() == 1
                    && g.first()
                        .and_then(|i| schema.columns.get(*i))
                        .map(|c| c.unique && c.name.eq_ignore_ascii_case(name))
                        .unwrap_or(false))
        });
        if let Some(gi) = group_pos {
            let group = schema.uniques[gi].clone();
            let target_q = qualify_table_name(session, table);
            let col_names: Vec<String> = group
                .iter()
                .filter_map(|c| schema.columns.get(*c).map(|c| c.name.to_string()))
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
            schema.uniques.remove(gi);
            if group.len() == 1 {
                if let Some(c) = group.first().and_then(|i| schema.columns.get_mut(*i)) {
                    c.unique = false;
                }
            }
            schema.name = table.to_string();
            access.alter_table(schema)?;
            return Ok(Outcome::ok_empty());
        }
    }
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
            .filter_map(|c| schema.columns.get(*c).map(|c| c.name.to_string()))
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

pub(crate) fn exec_create_view(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    or_replace: bool,
    columns: &[String],
    query_sql: &str,
) -> SqlResult<Outcome> {
    // Validate the view query (syntax, tables/columns, column alias count).
    let stmt = yasql_sql::parser::parse(query_sql)?;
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

pub(crate) fn exec_show_create_view(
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
    let _ = &session.user;
    let create = format!("CREATE VIEW `{}` AS {}", logical, v.query_sql);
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
            Value::Str("utf8mb4_0900_bin".to_string()),
        ]],
    })
}

fn escape_comment(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            '\'' => out.push_str("''"),
            c => out.push(c),
        }
    }
    out
}

fn default_literal(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Str(s) if s.eq_ignore_ascii_case("CURRENT_TIMESTAMP") => {
            "CURRENT_TIMESTAMP".to_string()
        }
        other => {
            let txt = other.to_text().unwrap_or_default();
            format!("'{}'", txt.replace('\\', "\\\\").replace('\'', "''"))
        }
    }
}

fn display_column_type(type_name: &str) -> String {
    let lower = type_name.to_ascii_lowercase();
    let base = lower.split(['(', ' ']).next().unwrap_or("");
    if matches!(base, "float" | "double" | "real") {
        let suffix = type_name
            .split_once(')')
            .map(|(_, rest)| rest.trim())
            .unwrap_or("");
        if suffix.is_empty() {
            base.to_string()
        } else {
            format!("{} {}", base, suffix)
        }
    } else {
        type_name.to_string()
    }
}

pub(crate) fn render_create_table(schema: &TableSchema) -> String {
    let mut parts = Vec::new();
    let table_charset = if schema.charset.is_empty() {
        "utf8mb4"
    } else {
        schema.charset.as_str()
    };
    let table_collation = if schema.collation.is_empty() {
        "utf8mb4_0900_bin"
    } else {
        schema.collation.as_str()
    };
    for c in &schema.columns {
        let ty = if c.type_name.is_empty() {
            c.ty.sql_name()
        } else {
            display_column_type(&c.type_name)
        };
        let mut s = format!("`{}` {}", c.name, ty);
        if matches!(c.ty, DataType::VarChar(_) | DataType::Text) {
            let col_cs = if c.charset.is_empty() {
                table_charset
            } else {
                c.charset.as_ref()
            };
            let col_coll = if c.collation.is_empty() {
                if col_cs.eq_ignore_ascii_case(table_charset) {
                    table_collation
                } else {
                    yasql_core::charset::find_charset(col_cs)
                        .map(|ch| ch.default_collation)
                        .unwrap_or(table_collation)
                }
            } else {
                c.collation.as_ref()
            };
            if !col_cs.eq_ignore_ascii_case(table_charset) {
                s.push_str(&format!(" CHARACTER SET {}", col_cs));
            }
            if !col_coll.eq_ignore_ascii_case(table_collation) {
                s.push_str(&format!(" COLLATE {}", col_coll));
            }
        }
        if !c.nullable {
            s.push_str(" NOT NULL");
        }
        if c.auto_increment {
            s.push_str(" AUTO_INCREMENT");
        }
        if let Some(d) = &c.default {
            s.push_str(" DEFAULT ");
            s.push_str(&default_literal(d));
        }
        if !c.comment.is_empty() {
            s.push_str(" COMMENT '");
            s.push_str(&escape_comment(&c.comment));
            s.push('\'');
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
    let mut secondary: Vec<(String, bool, String)> = Vec::new();
    for idx in &schema.indexes {
        let cols: Vec<String> = idx
            .columns
            .iter()
            .enumerate()
            .filter_map(|(ci, i)| {
                let c = schema.columns.get(*i)?;
                let pref = idx.prefixes.get(ci).and_then(|p| *p);
                Some(match pref {
                    Some(p) => format!("`{}`({})", c.name, p),
                    None => format!("`{}`", c.name),
                })
            })
            .collect();
        if cols.is_empty() {
            continue;
        }
        secondary.push((idx.name.clone(), idx.unique, cols.join(",")));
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
        let dup = schema.indexes.iter().any(|idx| {
            idx.unique
                && idx.columns.len() == group.len()
                && idx.columns.iter().all(|c| group.contains(c))
        });
        if dup {
            continue;
        }
        let name = schema
            .columns
            .get(group[0])
            .map(|c| c.name.to_string())
            .unwrap_or_else(|| format!("uk_{}", gi + 1));
        secondary.push((name.to_string(), true, cols.join(",")));
    }
    secondary.sort_by_key(|x| x.0.to_ascii_lowercase());
    for (name, unique, cols) in secondary {
        if unique {
            parts.push(format!("UNIQUE KEY `{}` ({})", name, cols));
        } else {
            parts.push(format!("KEY `{}` ({})", name, cols));
        }
    }
    for fk in &schema.foreign_keys {
        let mut s = format!(
            "CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({})",
            fk.name,
            fk_cols_sql(&fk.columns),
            split_table(&fk.ref_table).1,
            fk_cols_sql(&fk.ref_columns),
        );
        if !matches!(fk.on_delete, FkAction::Restrict | FkAction::NoAction) {
            s.push_str(&format!(" ON DELETE {}", fk.on_delete.as_sql()));
        }
        if !matches!(fk.on_update, FkAction::Restrict | FkAction::NoAction) {
            s.push_str(&format!(" ON UPDATE {}", fk.on_update.as_sql()));
        }
        parts.push(s);
    }
    let mut out = format!(
        "CREATE TABLE `{}` (\n  {}\n) ENGINE=InnoDB DEFAULT CHARSET={} COLLATE={}",
        schema.name,
        parts.join(",\n  "),
        table_charset,
        table_collation
    );
    if !schema.comment.is_empty() {
        out.push_str(" COMMENT='");
        out.push_str(&escape_comment(&schema.comment));
        out.push('\'');
    }
    out
}

pub(crate) fn show_warnings_columns() -> Vec<Column> {
    vec![
        Column::new("Level", DataType::VarChar(7)),
        Column::new("Code", DataType::Int),
        Column::new("Message", DataType::VarChar(512)),
    ]
}

pub(crate) fn describe_columns() -> Vec<Column> {
    vec![
        Column::new("Field", DataType::VarChar(64)),
        Column::new("Type", DataType::VarChar(64)),
        Column::new("Null", DataType::VarChar(3)),
        Column::new("Key", DataType::VarChar(3)),
        Column::new("Default", DataType::VarChar(255)),
        Column::new("Extra", DataType::VarChar(30)),
    ]
}

pub(crate) fn describe_outcome(schema: &TableSchema) -> Outcome {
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
            let typ = if c.type_name.is_empty() {
                c.ty.sql_name()
            } else {
                c.type_name.to_string()
            };
            vec![
                Value::Str(c.name.to_string()),
                Value::Str(typ),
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

pub(crate) fn show_full_columns_outcome(schema: &TableSchema) -> Outcome {
    let columns = vec![
        Column::new("Field", DataType::VarChar(64)),
        Column::new("Type", DataType::VarChar(64)),
        Column::new("Collation", DataType::VarChar(64)),
        Column::new("Null", DataType::VarChar(3)),
        Column::new("Key", DataType::VarChar(3)),
        Column::new("Default", DataType::VarChar(255)),
        Column::new("Extra", DataType::VarChar(30)),
        Column::new("Privileges", DataType::VarChar(80)),
        Column::new("Comment", DataType::VarChar(255)),
    ];
    let rows = schema
        .columns
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let explicit_unique = schema
                .indexes
                .iter()
                .any(|i| i.unique && i.columns.len() == 1 && i.columns[0] == idx);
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
            let typ = if c.type_name.is_empty() {
                c.ty.sql_name()
            } else {
                c.type_name.to_string()
            };
            let table_cs = if schema.charset.is_empty() { "utf8mb4" } else { schema.charset.as_str() };
            let table_coll = if schema.collation.is_empty() { "utf8mb4_0900_bin" } else { schema.collation.as_str() };
            let coll = match c.ty {
                DataType::VarChar(_) | DataType::Text => {
                    let cs = if c.charset.is_empty() { table_cs } else { c.charset.as_ref() };
                    let coll_name = if !c.collation.is_empty() {
                        c.collation.to_string()
                    } else if cs.eq_ignore_ascii_case(table_cs) {
                        table_coll.to_string()
                    } else {
                        yasql_core::charset::find_charset(cs)
                            .map(|ch| ch.default_collation.to_string())
                            .unwrap_or_else(|| table_coll.to_string())
                    };
                    Value::Str(coll_name)
                }
                _ => Value::Null,
            };
            vec![
                Value::Str(c.name.to_string()),
                Value::Str(typ),
                coll,
                Value::Str(if c.nullable { "YES" } else { "NO" }.to_string()),
                Value::Str(key.to_string()),
                c.default.clone().unwrap_or(Value::Null),
                Value::Str(if c.auto_increment { "auto_increment" } else { "" }.to_string()),
                Value::Str(String::new()),
                Value::Str(c.comment.to_string()),
            ]
        })
        .collect();
    Outcome::Rows { columns, rows }
}

pub(crate) fn show_index_outcome(schema: &TableSchema) -> Outcome {
    let columns = vec![
        Column::new("Table", DataType::VarChar(64)),
        Column::new("Non_unique", DataType::Int),
        Column::new("Key_name", DataType::VarChar(64)),
        Column::new("Seq_in_index", DataType::Int),
        Column::new("Column_name", DataType::VarChar(64)),
        Column::new("Collation", DataType::VarChar(1)),
        Column::new("Cardinality", DataType::BigInt),
        Column::new("Sub_part", DataType::BigInt),
        Column::new("Packed", DataType::VarChar(10)),
        Column::new("Null", DataType::VarChar(3)),
        Column::new("Index_type", DataType::VarChar(16)),
        Column::new("Comment", DataType::VarChar(255)),
        Column::new("Index_comment", DataType::VarChar(255)),
        Column::new("Visible", DataType::VarChar(3)),
        Column::new("Expression", DataType::VarChar(255)),
    ];
    let mut rows = Vec::new();
    let row = |label: &str, non_unique: i64, seq: usize, col: usize, idx_type: &str| -> Vec<Value> {
        let c = schema.columns.get(col);
        let name = c.map(|c| c.name.to_string()).unwrap_or_default();
        let nullable = c.map(|c| c.nullable).unwrap_or(true);
        vec![
            Value::Str(schema.name.clone()),
            Value::Int(non_unique),
            Value::Str(label.to_string()),
            Value::Int(seq as i64 + 1),
            Value::Str(name),
            Value::Str("A".to_string()),
            Value::Int(0),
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
    for (label, group) in schema.constraint_groups() {
        for (seq, col) in group.iter().enumerate() {
            rows.push(row(&label, 0, seq, *col, "BTREE"));
        }
    }
    for idx in &schema.indexes {
        for (seq, col) in idx.columns.iter().enumerate() {
            let mut r = row(&idx.name, if idx.unique { 0 } else { 1 }, seq, *col, "BTREE");
            if let Some(Some(p)) = idx.prefixes.get(seq) {
                r[7] = Value::Int(*p as i64);
            }
            rows.push(r);
        }
    }
    Outcome::Rows { columns, rows }
}


