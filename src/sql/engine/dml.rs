use super::*;

// -- DML --------------------------------------------------------------------

pub(crate) fn exec_insert(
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

pub(crate) fn qualified_schema_columns(schema: &TableSchema, table_name: &str) -> Vec<Column> {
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

pub(crate) fn exec_update(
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

pub(crate) fn exec_delete(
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
