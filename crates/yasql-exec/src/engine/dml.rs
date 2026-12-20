use super::*;

// -- DML --------------------------------------------------------------------

pub(crate) fn column_default_value(c: &Column) -> Value {
    if let Some(Value::Str(s)) = &c.default {
        if s.eq_ignore_ascii_case("CURRENT_TIMESTAMP")
            && matches!(c.ty, DataType::DateTime | DataType::Date)
        {
            let now = crate::engine::expr::now_string();
            if let Ok(v) = coerce_value(Value::Str(now), c) {
                return v;
            }
        }
    }
    c.default.clone().unwrap_or(Value::Null)
}

pub(crate) fn exec_insert(
    access: &mut dyn TableAccess,
    session: &mut Session,
    table_name: &str,
    columns: &Option<Vec<String>>,
    rows: &[Vec<Expr>],
) -> SqlResult<Outcome> {
    access.touch(table_name)?;
    let schema_arc = access.schema_arc(table_name);
    let schema_owned;
    let schema: &TableSchema = if let Some(a) = &schema_arc {
        a
    } else {
        schema_owned = require_schema(&*access, table_name, session)?;
        &schema_owned
    };
    let cols = &schema.columns;

    let indices: Vec<usize> = match columns {
        Some(names) => {
            let mut out = Vec::with_capacity(names.len());
            for n in names {
                let idx = find_column(cols, n).ok_or_else(|| unknown_column(n))?;
                if out.contains(&idx) {
                    return Err(MysqlError::new(
                        1110,
                        "42000",
                        format!("Column '{}' specified twice", n),
                    ));
                }
                out.push(idx);
            }
            out
        }
        None => {
            if !rows.is_empty() && rows.iter().all(|r| r.is_empty()) {
                Vec::new()
            } else {
                (0..cols.len()).collect()
            }
        }
    };

    let auto_idx = schema.auto_increment_column();
    // Fast path for common autocommit single-row literal INSERTs with no
    // triggers/FKs/prefix-unique indexes: validate/coerce directly and commit
    // once, falling back to the general path on any unusual case/error.
    if !access.is_transactional()
        && !access.locks_active()
        && rows.len() == 1
        && rows[0].iter().all(|e| matches!(e, Expr::Lit(_)))
        && !schema
            .indexes
            .iter()
            .any(|ix| ix.unique && ix.prefixes.iter().any(|p| p.is_some()))
        && schema.foreign_keys.is_empty()
        && !access.has_triggers(table_name)
    {
        let exprs = &rows[0];
        if exprs.len() == indices.len() {
            let mut row: Vec<Value> = cols
                .iter()
                .map(column_default_value)
                .collect();
            let mut ok = true;
            for (expr, idx) in exprs.iter().zip(indices.iter()) {
                if let Expr::Lit(v) = expr {
                    match coerce_value(v.clone(), &cols[*idx]) {
                        Ok(cv) => row[*idx] = cv,
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
            }
            if ok {
                for (i, c) in cols.iter().enumerate() {
                    if !c.nullable && row[i].is_null() && !c.auto_increment {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return match auto_idx {
                    Some(ai) => {
                        let generated = yasql_storage_api::needs_auto_value(row.get(ai));
                        let outcome = access.insert_auto(table_name, vec![row], ai)?;
                        let last_insert_id = if generated {
                            outcome.auto_ids.first().copied().unwrap_or(0) as u64
                        } else {
                            outcome.auto_ids.last().copied().unwrap_or(0) as u64
                        };
                        if generated {
                            session.last_insert_id = last_insert_id;
                        }
                        Ok(Outcome::ok(1, last_insert_id))
                    }
                    None => {
                        access.insert(table_name, vec![row])?;
                        Ok(Outcome::ok(1, 0))
                    }
                };
            }
        }
    }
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
            .map(column_default_value)
            .collect();
        for (expr, idx) in exprs.iter().zip(indices.iter()) {
            let v = if matches!(expr, Expr::Default) {
                column_default_value(&cols[*idx])
            } else {
                eval_expr(access, expr, cols, &row, session)?
            };
            row[*idx] = coerce_value(v, &cols[*idx])?;
        }

        for (i, c) in cols.iter().enumerate() {
            if !c.nullable && row[i].is_null() && !c.auto_increment {
                let provided = indices.contains(&i);
                if !provided && c.default.is_none() {
                    return Err(MysqlError::new(
                        1364,
                        "HY000",
                        format!("Field '{}' doesn't have a default value", c.name),
                    ));
                }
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

    // Unique indexes with prefix lengths compare truncated key parts.
    for idx in &schema.indexes {
        if !idx.unique || !idx.prefixes.iter().any(|p| p.is_some()) {
            continue;
        }
        let existing = access.scan(table_name)?;
        let mut seen: HashSet<String> = HashSet::new();
        for row in &existing {
            if let Some(k) = prefix_key_for(&row.values, &idx.columns, &idx.prefixes) {
                seen.insert(k);
            }
        }
        for row in &new_rows {
            if let Some(k) = prefix_key_for(row, &idx.columns, &idx.prefixes) {
                if seen.contains(&k) {
                    return Err(yasql_storage_api::duplicate_error(
                        table_name,
                        &idx.name,
                        row,
                        &idx.columns,
                    ));
                }
                seen.insert(k);
            }
        }
    }
    if access.is_transactional() || access.locks_active() {
        lock_table_for(&*access, session, table_name, DbLockMode::IntentionExclusive)?;
        for row in &new_rows {
            lock_insert_intentions_for_row(access, session, table_name, schema, row)?;
        }
    }
    let triggers_active = access.has_triggers(table_name);
    let fk_child = !schema.foreign_keys.is_empty() && fk_checks_enabled(session);
    if triggers_active || fk_child {
        let table_qualified = qualify_table_name(session, table_name);
        let mut reserved = if needs_auto > 0 {
            access.allocate_auto_ids(table_name, needs_auto)?
        } else {
            Vec::new()
        };
        let mut it = reserved.drain(..);
        let mut first_generated = 0u64;
        let mut last_auto = 0u64;
        let mut count = 0u64;
        for mut row in new_rows {
            if let Some(ai) = auto_idx {
                if row[ai].is_null() || matches!(row[ai], Value::Int(0)) {
                    if let Some(id) = it.next() {
                        row[ai] = Value::Int(id);
                        if first_generated == 0 {
                            first_generated = id.max(0) as u64;
                        }
                    }
                }
                last_auto = row[ai].as_i64().unwrap_or(0) as u64;
            }
            let mut before_slot = Some(row.clone());
            if triggers_active {
                fire_triggers(
                    access, session, table_name, "BEFORE", "INSERT", None, before_slot.as_mut(),
                )?;
            }
            let final_row = before_slot.unwrap();
            if fk_child {
                fk_validate_row_parents(access, schema, &table_qualified, &final_row)?;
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
        let last_insert_id = if first_generated != 0 {
            first_generated
        } else {
            last_auto
        };
        if first_generated != 0 {
            session.last_insert_id = first_generated;
        }
        return Ok(Outcome::ok(count, last_insert_id));
    }

    let affected = new_rows.len() as u64;
    match auto_idx {
        Some(ai) => {
            let first_generated = new_rows
                .iter()
                .position(|r| yasql_storage_api::needs_auto_value(r.get(ai)));
            let outcome = access.insert_auto(table_name, new_rows, ai)?;
            // MySQL reports the first auto-generated value of a multi-row
            // INSERT (GORM and other ORMs derive the remaining ids from it).
            let last_insert_id = first_generated
                .and_then(|pos| outcome.auto_ids.get(pos).copied())
                .unwrap_or_else(|| outcome.auto_ids.last().copied().unwrap_or(0)) as u64;
            if let Some(pos) = first_generated {
                if let Some(id) = outcome.auto_ids.get(pos) {
                    session.last_insert_id = (*id).max(0) as u64;
                }
            }
            Ok(Outcome::ok(affected, last_insert_id))
        }
        None => {
            access.insert(table_name, new_rows)?;
            Ok(Outcome::ok(affected, 0))
        }
    }
}

fn substitute_values_args(e: &Expr, incoming: &[Value], cols: &[Column]) -> Expr {
    match e {
        Expr::Func(n, args) if n.eq_ignore_ascii_case("VALUES") && args.len() == 1 => {
            if let Expr::Col(cname) = &args[0] {
                if let Some(idx) = find_column(cols, cname) {
                    return Expr::Lit(incoming.get(idx).cloned().unwrap_or(Value::Null));
                }
            }
            e.clone()
        }
        Expr::Func(n, args) => Expr::Func(
            n.clone(),
            args.iter()
                .map(|a| substitute_values_args(a, incoming, cols))
                .collect(),
        ),
        Expr::Bin(l, op, r) => Expr::Bin(
            Box::new(substitute_values_args(l, incoming, cols)),
            *op,
            Box::new(substitute_values_args(r, incoming, cols)),
        ),
        Expr::Not(x) => Expr::Not(Box::new(substitute_values_args(x, incoming, cols))),
        Expr::Neg(x) => Expr::Neg(Box::new(substitute_values_args(x, incoming, cols))),
        Expr::IsNull(x, n) => Expr::IsNull(Box::new(substitute_values_args(x, incoming, cols)), *n),
        Expr::Cast(x, ty) => Expr::Cast(Box::new(substitute_values_args(x, incoming, cols)), *ty),
        Expr::Case { operand, whens, default } => Expr::Case {
            operand: operand.as_ref().map(|o| Box::new(substitute_values_args(o, incoming, cols))),
            whens: whens
                .iter()
                .map(|(c, v)| (substitute_values_args(c, incoming, cols), substitute_values_args(v, incoming, cols)))
                .collect(),
            default: default.as_ref().map(|d| Box::new(substitute_values_args(d, incoming, cols))),
        },
        other => other.clone(),
    }
}

pub(crate) fn exec_insert_on_dup(
    access: &mut dyn TableAccess,
    session: &mut Session,
    table_name: &str,
    columns: &Option<Vec<String>>,
    rows: &[Vec<Expr>],
    updates: &[(String, Expr)],
) -> SqlResult<Outcome> {
    access.touch(table_name)?;
    let schema = require_schema(&*access, table_name, session)?;
    let cols = qualified_schema_columns(&schema, table_name);
    let indices: Vec<usize> = match columns {
        Some(names) => {
            let mut out = Vec::with_capacity(names.len());
            for n in names {
                out.push(find_column(&schema.columns, n).ok_or_else(|| unknown_column(n))?);
            }
            out
        }
        None => (0..schema.columns.len()).collect(),
    };
    for (col_name, _) in updates {
        if find_column(&cols, col_name).is_none() {
            return Err(unknown_column(col_name));
        }
    }
    let mut affected = 0u64;
    let mut last_insert_id = 0u64;
    for row_exprs in rows {
        // Evaluate incoming row values for VALUES(col) and conflict lookup.
        let mut incoming: Vec<Value> = schema
            .columns
            .iter()
            .map(column_default_value)
            .collect();
        for (expr, idx) in row_exprs.iter().zip(indices.iter()) {
            let v = if matches!(expr, Expr::Default) {
                column_default_value(&schema.columns[*idx])
            } else {
                eval_expr(access, expr, &cols, &incoming, session)?
            };
            incoming[*idx] = coerce_value(v, &cols[*idx])?;
        }
        match exec_insert(
            access,
            session,
            table_name,
            columns,
            std::slice::from_ref(row_exprs),
        ) {
            Ok(Outcome::Ok { affected: a, last_insert_id: lid, .. }) => {
                affected += a;
                if lid != 0 && last_insert_id == 0 {
                    last_insert_id = lid;
                }
            }
            Ok(_) => {}
            Err(e) if e.code == 1062 || e.code == 1586 || e.code == 1022 => {
                let pk_cols: Vec<usize> = schema
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.primary_key)
                    .map(|(i, _)| i)
                    .collect();
                let mut groups: Vec<Vec<usize>> = Vec::new();
                if !pk_cols.is_empty() {
                    groups.push(pk_cols);
                }
                for g in &schema.uniques {
                    groups.push(g.clone());
                }
                for idx in &schema.indexes {
                    if idx.unique {
                        groups.push(idx.columns.clone());
                    }
                }
                let mut existing: Option<(RowId, Vec<Value>)> = None;
                for g in &groups {
                    if g.is_empty() || g.iter().any(|i| incoming.get(*i).map(|v| v.is_null()).unwrap_or(true)) {
                        continue;
                    }
                    let key: Vec<Value> = g.iter().map(|i| incoming[*i].clone()).collect();
                    if let Some(id) = access.lookup_unique(table_name, g, &key)? {
                        if let Some(r) = access.get_row(table_name, id)? {
                            existing = Some((id, r.values));
                            break;
                        }
                    }
                }
                let Some((row_id, old_vals)) = existing else {
                    return Err(e);
                };
                let mut new_vals = old_vals.clone();
                for (col_name, expr) in updates {
                    let idx = find_column(&cols, col_name).ok_or_else(|| unknown_column(col_name))?;
                    let expr2 = substitute_values_args(expr, &incoming, &schema.columns);
                    let v = if matches!(expr2, Expr::Default) {
                        column_default_value(&schema.columns[idx])
                    } else {
                        eval_expr(access, &expr2, &cols, &new_vals, session)?
                    };
                    new_vals[idx] = coerce_value(v, &cols[idx])?;
                }
                let patch: Vec<(usize, Value)> = new_vals
                    .iter()
                    .enumerate()
                    .filter(|(i, v)| old_vals.get(*i) != Some(*v))
                    .map(|(i, v)| (i, v.clone()))
                    .collect();
                if !patch.is_empty() {
                    access.update(table_name, &[(row_id, patch)])?;
                    affected += 2;
                }
            }
            Err(e) => return Err(e),
        }
    }
    if last_insert_id == 0 && updates.iter().any(|(_, e)| expr_has_last_insert_id(e)) {
        last_insert_id = session.last_insert_id;
    }
    Ok(Outcome::ok(affected, last_insert_id))
}

fn expr_has_last_insert_id(e: &Expr) -> bool {
    match e {
        Expr::Func(n, args) => {
            n.eq_ignore_ascii_case("LAST_INSERT_ID")
                || args.iter().any(expr_has_last_insert_id)
        }
        Expr::Bin(l, _, r) => expr_has_last_insert_id(l) || expr_has_last_insert_id(r),
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            expr_has_last_insert_id(x)
        }
        Expr::Like(a, b, _) => expr_has_last_insert_id(a) || expr_has_last_insert_id(b),
        Expr::In(a, list, _) => {
            expr_has_last_insert_id(a) || list.iter().any(expr_has_last_insert_id)
        }
        Expr::Between(a, b, c, _) => {
            expr_has_last_insert_id(a)
                || expr_has_last_insert_id(b)
                || expr_has_last_insert_id(c)
        }
        Expr::Case { operand, whens, default } => {
            operand.as_deref().map(expr_has_last_insert_id).unwrap_or(false)
                || whens.iter().any(|(c, v)| {
                    expr_has_last_insert_id(c) || expr_has_last_insert_id(v)
                })
                || default.as_deref().map(expr_has_last_insert_id).unwrap_or(false)
        }
        Expr::Row(items) => items.iter().any(expr_has_last_insert_id),
        _ => false,
    }
}

pub(crate) fn qualified_schema_columns(schema: &TableSchema, table_name: &str) -> Vec<Column> {
    let qualifier = split_table(table_name).1.to_string();
    schema
        .columns
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.qualifier = (qualifier.clone()).into();
            c.qualifier_full = (table_name.to_string()).into();
            c
        })
        .collect()
}

pub(crate) fn exec_delete_join(
    access: &mut dyn TableAccess,
    session: &mut Session,
    targets: &[String],
    base_table: &str,
    base_alias: Option<&str>,
    joins: &[JoinClause],
    filter: &Option<Expr>,
) -> SqlResult<Outcome> {
    let synthetic = SelectStmt {
        ctes: Vec::new(),
        set_ops: Vec::new(),
        left_branch: None,
        items: vec![SelectItem::Star],
        distinct: false,
        calc_found_rows: false,
        table: Some(base_table.to_string()),
        derived: None,
        values: None,
        table_alias: base_alias.map(|s| s.to_string()),
        table_alias_cols: Vec::new(),
        joins: joins.to_vec(),
        filter: filter.clone(),
        order: Vec::new(),
        limit: None,
        offset: 0,
        limit_param: None,
        offset_param: None,
        group_by: Vec::new(),
        having: None,
        into: None,
        lock: None,
    };
    let (cols, rows) = load_joined_sources(access, session, &synthetic, &HashMap::new())?;
    let mut qualifiers: Vec<(String, String)> = Vec::new();
    let base_q = base_alias.unwrap_or_else(|| split_table(base_table).1).to_string();
    let base_full = qualify_table_name(session, base_table);
    qualifiers.push((base_q.to_ascii_lowercase(), base_full.clone()));
    for j in joins {
        let q = j
            .alias
            .clone()
            .unwrap_or_else(|| split_table(&j.table).1.to_string());
        qualifiers.push((q.to_ascii_lowercase(), qualify_table_name(session, &j.table)));
    }
    let targets_lc: Vec<String> = targets.iter().map(|t| t.to_ascii_lowercase()).collect();
    let mut delete_ids: HashMap<String, Vec<RowId>> = HashMap::new();
    for (short, full) in &qualifiers {
        if !targets_lc.iter().any(|t| t == short || t == &full.to_ascii_lowercase()) {
            continue;
        }
        let schema = require_schema(&*access, full, session)?;
        let pk_cols: Vec<usize> = schema
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.primary_key)
            .map(|(i, _)| i)
            .collect();
        for row in &rows {
            let mut row_id: Option<RowId> = None;
            if !pk_cols.is_empty() {
                let mut key_vals = Vec::new();
                let mut ok = true;
                for p in &pk_cols {
                    let cname = &schema.columns[*p].name;
                    let found = cols
                        .iter()
                        .position(|c| {
                            c.qualifier.eq_ignore_ascii_case(short)
                                && c.name.eq_ignore_ascii_case(cname)
                        })
                        .or_else(|| cols.iter().position(|c| c.name.eq_ignore_ascii_case(cname)));
                    match found {
                        Some(ci) => key_vals.push(row.get(ci).cloned().unwrap_or(Value::Null)),
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && !key_vals.iter().any(|v| v.is_null()) {
                    row_id = access.lookup_unique(full, &pk_cols, &key_vals)?;
                }
            }
            if let Some(id) = row_id {
                let entry = delete_ids.entry(full.clone()).or_default();
                if !entry.contains(&id) {
                    entry.push(id);
                }
            }
        }
    }
    let mut affected = 0u64;
    for (full, ids) in delete_ids {
        if !ids.is_empty() {
            affected += access.delete(&full, &ids)?;
        }
    }
    Ok(Outcome::ok(affected, 0))
}

pub(crate) fn exec_update_join(
    access: &mut dyn TableAccess,
    session: &mut Session,
    base_table: &str,
    base_alias: Option<&str>,
    joins: &[JoinClause],
    sets: &[(String, Expr)],
    filter: &Option<Expr>,
) -> SqlResult<Outcome> {
    let synthetic = SelectStmt {
        ctes: Vec::new(),
        set_ops: Vec::new(),
        left_branch: None,
        items: vec![SelectItem::Star],
        distinct: false,
        calc_found_rows: false,
        table: Some(base_table.to_string()),
        derived: None,
        values: None,
        table_alias: base_alias.map(|s| s.to_string()),
        table_alias_cols: Vec::new(),
        joins: joins.to_vec(),
        filter: filter.clone(),
        order: Vec::new(),
        limit: None,
        offset: 0,
        limit_param: None,
        offset_param: None,
        group_by: Vec::new(),
        having: None,
        into: None,
        lock: None,
    };
    let (cols, rows) = load_joined_sources(access, session, &synthetic, &HashMap::new())?;
    // Collect table qualifiers in the join scope.
    let mut qualifiers: Vec<(String, String)> = Vec::new();
    let base_q = base_alias.unwrap_or_else(|| split_table(base_table).1).to_string();
    let base_full = qualify_table_name(session, base_table);
    qualifiers.push((base_q.to_ascii_lowercase(), base_full.clone()));
    for j in joins {
        let q = j
            .alias
            .clone()
            .unwrap_or_else(|| split_table(&j.table).1.to_string());
        qualifiers.push((q.to_ascii_lowercase(), qualify_table_name(session, &j.table)));
    }
    // Resolve update targets to (table qualifier/real table, column index).
    let mut targets: Vec<(String, String, usize, Expr)> = Vec::new();
    for (col_name, expr) in sets {
        let (qopt, cname) = match col_name.split_once('.') {
            Some((q, c)) => (Some(q.to_ascii_lowercase()), c.to_string()),
            None => (None, col_name.clone()),
        };
        let mut resolved: Option<(String, String, usize)> = None;
        if let Some(q) = qopt {
            for (short, full) in &qualifiers {
                if *short == q {
                    let schema = require_schema(&*access, full, session)?;
                    if let Some(idx) = find_column(&schema.columns, &cname) {
                        resolved = Some((q.clone(), full.clone(), idx));
                        break;
                    }
                }
            }
            if resolved.is_none() {
                // try base table alias / real name directly
                let full = base_full.clone();
                let schema = require_schema(&*access, &full, session)?;
                if let Some(idx) = find_column(&schema.columns, &cname) {
                    resolved = Some((base_q.to_ascii_lowercase(), full, idx));
                }
            }
        } else {
            let mut matches: Vec<(String, String, usize)> = Vec::new();
            for (short, full) in &qualifiers {
                let schema = require_schema(&*access, full, session)?;
                if let Some(idx) = find_column(&schema.columns, &cname) {
                    matches.push((short.clone(), full.clone(), idx));
                }
            }
            if matches.len() > 1 {
                return Err(MysqlError::new(
                    1052,
                    "23000",
                    format!("Column '{}' in field list is ambiguous", cname),
                ));
            }
            resolved = matches.into_iter().next();
        }
        let Some((q, full, idx)) = resolved else {
            return Err(unknown_column(col_name));
        };
        targets.push((q, full, idx, expr.clone()));
    }
    // Load schemas for each target table.
    let mut schemas: HashMap<String, TableSchema> = HashMap::new();
    for (_, full, _, _) in &targets {
        if !schemas.contains_key(full) {
            schemas.insert(full.clone(), require_schema(&*access, full, session)?);
        }
    }
    // Build combined qualified columns used for expression evaluation.
    let eval_cols: Vec<Column> = cols.clone();
    // Track patches per (table full, rowid).
    let mut patches: HashMap<(String, RowId), HashMap<usize, Value>> = HashMap::new();
    for row in &rows {
        for (q, full, col_idx, expr) in &targets {
            let schema = schemas.get(full).unwrap();
            // Find row id in target table using primary key columns from combined row.
            let qualifier_short = qualifiers
                .iter()
                .find(|(_, f)| f == full)
                .map(|(s, _)| s.clone())
                .unwrap_or_else(|| q.clone());
            let pk_cols: Vec<usize> = schema
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.primary_key)
                .map(|(i, _)| i)
                .collect();
            let mut row_id: Option<RowId> = None;
            if !pk_cols.is_empty() {
                let mut key_vals = Vec::new();
                let mut ok = true;
                for p in &pk_cols {
                    let cname = &schema.columns[*p].name;
                    let full_name = format!("{}.{}", qualifier_short, cname);
                    let alt_name = format!("{}.{}", q, cname);
                    let found = cols
                        .iter()
                        .position(|c| c.qualifier.eq_ignore_ascii_case(&qualifier_short) && c.name.eq_ignore_ascii_case(cname))
                        .or_else(|| cols.iter().position(|c| c.name.eq_ignore_ascii_case(&full_name)))
                        .or_else(|| cols.iter().position(|c| c.name.eq_ignore_ascii_case(&alt_name)))
                        .or_else(|| cols.iter().position(|c| c.name.eq_ignore_ascii_case(cname)));
                    match found {
                        Some(ci) => key_vals.push(row.get(ci).cloned().unwrap_or(Value::Null)),
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && !key_vals.iter().any(|v| v.is_null()) {
                    row_id = access.lookup_unique(full, &pk_cols, &key_vals)?;
                }
            }
            let Some(id) = row_id else {
                continue;
            };
            let v = if matches!(expr, Expr::Default) {
                column_default_value(&schema.columns[*col_idx])
            } else {
                eval_expr(access, expr, &eval_cols, row, session)?
            };
            let coerced = coerce_value(v, &schema.columns[*col_idx])?;
            patches
                .entry((full.clone(), id))
                .or_default()
                .insert(*col_idx, coerced);
        }
    }
    let mut affected = 0u64;
    for ((table, id), patch_map) in patches {
        let patch: Vec<(usize, Value)> = patch_map.into_iter().collect();
        if !patch.is_empty() {
            affected += access.update(&table, &[(id, patch)])?;
        }
    }
    Ok(Outcome::ok(affected, 0))
}

/// Recognise a SET list consisting solely of `col = col +/- integer_literal`
/// over non-indexed integer columns, suitable for the storage fast path that
/// applies deltas directly against the latest committed row.
fn increment_specs(
    schema: &TableSchema,
    cols: &[yasql_core::types::Column],
    targets: &[(usize, &Expr)],
) -> Option<Vec<(usize, i64)>> {
    if targets.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(targets.len());
    let mut seen: Vec<usize> = Vec::new();
    for (idx, expr) in targets {
        let expr = *expr;
        let col = schema.columns.get(*idx)?;
        if !matches!(col.ty, DataType::Int | DataType::BigInt) {
            return None;
        }
        if col.primary_key || col.unique || col.auto_increment {
            return None;
        }
        if schema.uniques.iter().any(|g| g.contains(idx))
            || schema.indexes.iter().any(|ix| ix.columns.contains(idx))
            || seen.contains(idx)
        {
            return None;
        }
        seen.push(*idx);
        let delta = match expr {
            Expr::Bin(l, BinOp::Add, r) => match (&**l, &**r) {
                (Expr::Col(c), Expr::Lit(Value::Int(n))) => {
                    if find_column(cols, c) != Some(*idx) {
                        return None;
                    }
                    *n
                }
                _ => return None,
            },
            Expr::Bin(l, BinOp::Sub, r) => match (&**l, &**r) {
                (Expr::Col(c), Expr::Lit(Value::Int(n))) => {
                    if find_column(cols, c) != Some(*idx) || *n == i64::MIN {
                        return None;
                    }
                    -*n
                }
                _ => return None,
            },
            _ => return None,
        };
        out.push((*idx, delta));
    }
    Some(out)
}

fn reject_update_aggregate(e: &Expr) -> SqlResult<()> {
    match e {
        Expr::Func(name, args) if is_aggregate_name(name) => {
            if args.iter().any(|a| matches!(a, Expr::Star)) {
                Err(MysqlError::syntax(format!(
                    "You have an error in your SQL syntax near '{}(*)'",
                    name.to_ascii_uppercase()
                )))
            } else {
                Err(MysqlError::new(
                    1235,
                    "42000",
                    "This version of MySQL doesn't yet support 'aggregation in UPDATE'",
                ))
            }
        }
        Expr::Func(_, args) => {
            for a in args {
                reject_update_aggregate(a)?;
            }
            Ok(())
        }
        Expr::Bin(l, _, r) => {
            reject_update_aggregate(l)?;
            reject_update_aggregate(r)
        }
        Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => {
            reject_update_aggregate(x)
        }
        Expr::Like(a, b, _) => {
            reject_update_aggregate(a)?;
            reject_update_aggregate(b)
        }
        Expr::In(a, list, _) => {
            reject_update_aggregate(a)?;
            for x in list {
                reject_update_aggregate(x)?;
            }
            Ok(())
        }
        Expr::Between(a, b, c, _) => {
            reject_update_aggregate(a)?;
            reject_update_aggregate(b)?;
            reject_update_aggregate(c)
        }
        Expr::Case { operand, whens, default } => {
            if let Some(o) = operand {
                reject_update_aggregate(o)?;
            }
            for (c, v) in whens {
                reject_update_aggregate(c)?;
                reject_update_aggregate(v)?;
            }
            if let Some(d) = default {
                reject_update_aggregate(d)?;
            }
            Ok(())
        }
        Expr::Row(items) => {
            for it in items {
                reject_update_aggregate(it)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) fn exec_update(
    access: &mut dyn TableAccess,
    session: &mut Session,
    table_name: &str,
    sets: &[(String, Expr)],
    filter: &Option<Expr>,
    order_by: &[(String, bool)],
    limit: Option<u64>,
) -> SqlResult<Outcome> {
    access.touch(table_name)?;
    let schema = require_schema(&*access, table_name, session)?;
    let cols_owned = qualified_schema_columns(&schema, table_name);
    let cols = &cols_owned;

    let mut targets = Vec::with_capacity(sets.len());
    for (name, expr) in sets {
        validate_expr(expr, cols)?;
        reject_update_aggregate(expr)?;
        let idx = find_column(cols, name).ok_or_else(|| unknown_column(name))?;
        targets.push((idx, expr));
    }
    if let Some(f) = filter {
        validate_expr(f, cols)?;
    }
    if access.is_transactional() {
        access.refresh_read_view()?;
    }

    if access.is_transactional() || access.locks_active() {
        lock_table_for(&*access, session, table_name, DbLockMode::IntentionExclusive)?;
        if access.is_transactional() {
            lock_filter_gaps(
                access,
                session,
                table_name,
                cols,
                &schema,
                filter,
                DbLockMode::Exclusive,
            )?;
        }
    }
    let triggers_active = access.has_triggers(table_name);
    let fks_active = fk_checks_enabled(session)
        && (!schema.foreign_keys.is_empty() || access.has_fk_involvement(table_name));
    let row_path = triggers_active || fks_active;
    let table_qualified = if fks_active {
        qualify_table_name(session, table_name)
    } else {
        String::new()
    };
    if !row_path
        && !access.is_transactional()
        && !access.locks_active()
        && order_by.is_empty()
        && limit.is_none()
    {
        if let Some((_, key_col, key_val)) = indexed_equality(&schema, filter) {
            if let Some(incs) = increment_specs(&schema, cols, &targets) {
                if let Some(affected) =
                    access.increment_by_unique(table_name, &[key_col], &[key_val], &incs)?
                {
                    return Ok(Outcome::ok(affected, 0));
                }
            }
        }
    }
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

            let mut matched_rows: Vec<StoredRow> = Vec::new();
            for stored in source_rows {
                let matches = match filter {
                    Some(f) => eval_bool(access, f, cols, &stored.values, session)?,
                    None => true,
                };
                if matches {
                    matched_rows.push(stored);
                }
            }
            if !order_by.is_empty() {
                let mut keyed: Vec<(Vec<Value>, StoredRow)> = Vec::with_capacity(matched_rows.len());
                for row in matched_rows {
                    let mut keys = Vec::with_capacity(order_by.len());
                    for (name, _) in order_by {
                        keys.push(order_key_value(
                            access,
                            session,
                            name,
                            cols,
                            &row.values,
                            cols,
                            &row.values,
                            None,
                        )?);
                    }
                    keyed.push((keys, row));
                }
                keyed.sort_by(|(ak, _), (bk, _)| {
                    for (k, (_, asc)) in order_by.iter().enumerate() {
                        let ord = cmp_for_sort(&ak[k], &bk[k]);
                        if ord != Ordering::Equal {
                            return if *asc { ord } else { ord.reverse() };
                        }
                    }
                    Ordering::Equal
                });
                matched_rows = keyed.into_iter().map(|(_, row)| row).collect();
            }
            if let Some(n) = limit {
                matched_rows.truncate(n as usize);
            }
            let candidates: Vec<RowId> = matched_rows.into_iter().map(|r| r.id).collect();
            for id in &candidates {
                if access.is_transactional() {
                    lock_row_for(&*access, session, table_name, *id, DbLockMode::Exclusive)?;
                } else if access.locks_active() {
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
                    let v = if matches!(expr, Expr::Default) {
                        column_default_value(&cols[*idx])
                    } else {
                        eval_expr(access, expr, cols, &new_row, session)?
                    };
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
                if access.is_transactional() || access.locks_active() {
                    let key_changed = indexed_lock_columns(&schema)
                        .into_iter()
                        .any(|i| stored.values.get(i) != new_row.get(i));
                    if key_changed {
                        lock_insert_intentions_for_row(
                            access,
                            session,
                            table_name,
                            &schema,
                            &new_row,
                        )?;
                    }
                }
                updates.push((id, stored.values, new_row));
            }
            let matched_count = updates.len() as u64;
            let changed_count = updates
                .iter()
                .filter(|(_, old, new)| old != new)
                .count() as u64;
            let affected_count = if session.found_rows {
                matched_count
            } else {
                changed_count
            };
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
                let _ = access.update_at(table_name, &changes, snap)?;
                return Ok(affected_count);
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
                let did_change = old_vals != final_new;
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
                if session.found_rows || did_change {
                    affected += 1;
                }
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
    if access.is_transactional() {
        access.refresh_read_view()?;
    }
    if access.is_transactional() || access.locks_active() {
        lock_table_for(&*access, session, table_name, DbLockMode::IntentionExclusive)?;
        if access.is_transactional() {
            lock_filter_gaps(
                access,
                session,
                table_name,
                cols,
                &schema,
                filter,
                DbLockMode::Exclusive,
            )?;
        }
    }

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
        } else if access.locks_active() {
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
    let fks_active = fk_checks_enabled(session)
        && (!schema.foreign_keys.is_empty() || access.has_fk_involvement(table_name));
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
