use super::*;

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
                    c.qualifier = (qualifier.clone()).into();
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
                        c.qualifier = (qualifier.clone()).into();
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

pub(crate) fn null_bool(v: &Value) -> Option<bool> {
    if v.is_null() {
        None
    } else {
        Some(v.truthy())
    }
}

pub fn eval_expr(access: &mut dyn TableAccess, e: &Expr, cols: &[Column], row: &[Value], session: &mut Session) -> SqlResult<Value> {
    match e {
        Expr::Lit(v) => Ok(v.clone()),
        Expr::Row(_) => Err(MysqlError::new(
            1241,
            "21000",
            "Operand should contain 1 column(s)",
        )),
        Expr::Star => Err(MysqlError::syntax("unexpected '*' in expression")),
        Expr::Col(name) => match resolve_column(cols, name) {
            Ok(idx) => Ok(row.get(idx).cloned().unwrap_or(Value::Null)),
            Err(e) if e.code == 1054 || e.code == 1146 => {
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
            BinOp::Add | BinOp::Sub => {
                if let Some(Expr::Func(f, inner)) = Some(&**r) {
                    if f.eq_ignore_ascii_case("INTERVAL") {
                        let base = eval_expr(access, l, cols, row, session)?;
                        if !base.is_null() {
                            if let Some(p) = date_parts_of(&base) {
                                let n = arg_value(access, inner, 0, cols, row, session)?
                                    .as_i64()
                                    .unwrap_or(0);
                                let unit = arg_value(access, inner, 1, cols, row, session)?
                                    .to_text()
                                    .unwrap_or_default()
                                    .to_uppercase();
                                let sign = if matches!(op, BinOp::Sub) { -1 } else { 1 };
                                return Ok(Value::Str(add_interval(p, sign * n, &unit)));
                            }
                        }
                        return Ok(Value::Null);
                    }
                }
                arith(access, op, l, r, cols, row, session)
            }
            BinOp::Mul | BinOp::Div | BinOp::Mod => {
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
            let is_row_lhs = matches!(&**left, Expr::Row(_) | Expr::Subquery(_))
                || list.iter().any(|it| matches!(it, Expr::Row(_) | Expr::Subquery(_)));
            if is_row_lhs {
                let lrow = eval_row_operand(access, session, left, cols, row)?;
                let mut saw_null = false;
                let mut found = false;
                for item in list {
                    let irow = eval_row_operand(access, session, item, cols, row)?;
                    let (Some(lr), Some(ir)) = (&lrow, &irow) else {
                        saw_null = true;
                        continue;
                    };
                    if lr.len() != ir.len() {
                        return Err(MysqlError::new(1241, "21000", "Operand should contain 1 column(s)"));
                    }
                    let mut all_eq = true;
                    let mut has_null = false;
                    for (a, b) in lr.iter().zip(ir.iter()) {
                        if a.is_null() || b.is_null() {
                            has_null = true;
                        } else if cmp_values(a, b) != Some(Ordering::Equal) {
                            all_eq = false;
                            break;
                        }
                    }
                    if all_eq && !has_null {
                        found = true;
                        break;
                    }
                    if all_eq && has_null {
                        saw_null = true;
                    }
                }
                let result = if found {
                    !*negated
                } else if saw_null {
                    return Ok(Value::Null);
                } else {
                    *negated
                };
                return Ok(Value::Int(result as i64));
            }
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
        Expr::UserVar(name) => Ok(match session.user_vars.get(name).cloned() {
            Some(Value::Decimal(digits, scale)) => {
                Value::Str(crate::types::format_decimal(digits, scale))
            }
            Some(v) => v,
            None => Value::Null,
        }),
        Expr::Func(name, args) => eval_func(access, name, args, cols, row, session),
        Expr::Window { .. } => Err(MysqlError::new(
            3593,
            "HY000",
            "You cannot use the window function in this context.",
        )),
    }
}

/// `CAST(x AS type)` coercion.
fn temporal_compact_number(s: &str) -> Option<f64> {
    if !s.contains(['-', '/', ':', ' ', 'T']) {
        return None;
    }
    let p = crate::types::parse_datetime_parts(s)?;
    if s.contains(':') && !s.contains('-') && !s.contains('/') {
        return Some((p.3 as f64) * 10000.0 + (p.4 as f64) * 100.0 + p.5 as f64);
    }
    let date = (p.0 as f64) * 10000.0 + (p.1 as f64) * 100.0 + p.2 as f64;
    if s.contains(':') || s.contains(' ') || s.contains('T') {
        Some(
            date * 1_000_000.0
                + (p.3 as f64) * 10000.0
                + (p.4 as f64) * 100.0
                + p.5 as f64,
        )
    } else {
        Some(date)
    }
}

fn numeric_text_of(v: &Value) -> String {
    match v {
        Value::Str(s) => match temporal_compact_number(s) {
            Some(n) if n.fract() == 0.0 && n.abs() < 1e15 => format!("{}", n as i64),
            Some(n) => format!("{}", n),
            None => s.clone(),
        },
        Value::Bytes(b) => numeric_text_of(&Value::Str(String::from_utf8_lossy(b).into_owned())),
        other => other.to_text().unwrap_or_default(),
    }
}

pub(crate) fn cast_value(v: Value, ty: &DataType) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    match ty {
        DataType::Int | DataType::BigInt => {
            if let Value::Decimal(d, 0) = &v {
                if *d >= 0 && *d <= u64::MAX as i128 {
                    return Value::Int((*d as u64) as i64);
                }
            }
            let txt = numeric_text_of(&v);
            Value::Int(parse_i64(&txt).or_else(|| parse_f64(&txt).map(|f| f as i64)).unwrap_or(0))
        }
        DataType::Double => {
            let txt = numeric_text_of(&v);
            Value::Double(parse_f64(&txt).unwrap_or(0.0))
        }
        DataType::Decimal { scale, .. } => {
            let txt = numeric_text_of(&v);
            match crate::types::parse_decimal(&Value::Str(txt), *scale) {
                Some(digits) => Value::Decimal(digits, *scale),
                None => Value::Decimal(0, *scale),
            }
        }
        DataType::Date => {
            let txt = v.to_text().unwrap_or_default();
            if txt.chars().all(|c| c.is_ascii_digit()) && txt.len() > 8 {
                return Value::Null;
            }
            match crate::types::normalize_date(&txt) {
                Some(x) => Value::Str(x),
                None => Value::Null,
            }
        }
        DataType::DateTime => {
            let txt = v.to_text().unwrap_or_default();
            match crate::types::normalize_datetime(&txt) {
                Some(x) => Value::Str(x),
                None => Value::Null,
            }
        }
        DataType::Time => {
            if matches!(v, Value::Double(_) | Value::Decimal(_, _)) {
                let txt = v.to_text().unwrap_or_default();
                let (int_part, frac_part) = match txt.split_once('.') {
                    Some((a, b)) => (a.to_string(), b.to_string()),
                    None => (txt.clone(), String::new()),
                };
                let n: i64 = int_part.parse().unwrap_or(0);
                let neg = n < 0 || int_part.starts_with('-');
                let a = n.abs();
                let hh = (a / 10000) % 1000;
                let mm = (a / 100) % 100;
                let ss = a % 100;
                if mm > 59 || ss > 59 || hh > 838 {
                    return Value::Null;
                }
                let frac_digits: String = frac_part.chars().take(6).collect();
                let frac = if frac_digits.is_empty() {
                    String::new()
                } else {
                    let padded = format!("{:0<6}", frac_digits);
                    let trimmed = padded.trim_end_matches('0');
                    if trimmed.is_empty() { String::new() } else { format!(".{}", trimmed) }
                };
                let max = hh == 838 && mm == 59 && ss == 59;
                let frac = if max { String::new() } else { frac };
                return Value::Str(format!(
                    "{}{:02}:{:02}:{:02}{}",
                    if neg { "-" } else { "" },
                    hh,
                    mm,
                    ss,
                    frac
                ));
            }
            if let Some(n) = match &v {
                Value::Int(i) => Some(*i),
                _ => None,
            } {
                let neg = n < 0;
                let a = n.abs();
                let hh = (a / 10000) % 1000;
                let mm = (a / 100) % 100;
                let ss = a % 100;
                if mm > 59 || ss > 59 || hh > 838 {
                    return Value::Null;
                }
                return Value::Str(format!(
                    "{}{:02}:{:02}:{:02}",
                    if neg { "-" } else { "" },
                    hh,
                    mm,
                    ss
                ));
            }
            let txt = v.to_text().unwrap_or_default();
            let txt_trim = txt.trim();
            if txt_trim.chars().next().map(|c| c == '-' || c == '+').unwrap_or(false)
                && txt_trim[1..].chars().all(|c| c.is_ascii_digit())
                && txt_trim.len() <= 7
            {
                let neg = txt_trim.starts_with('-');
                let digits = txt_trim.trim_start_matches(['-', '+']);
                let padded = format!("{:0>6}", digits);
                let hh: u32 = padded[0..2].parse().unwrap_or(0);
                let mm: u32 = padded[2..4].parse().unwrap_or(0);
                let ss: u32 = padded[4..6].parse().unwrap_or(0);
                if mm <= 59 && ss <= 59 && hh <= 838 {
                    return Value::Str(format!(
                        "{}{:02}:{:02}:{:02}",
                        if neg { "-" } else { "" },
                        hh, mm, ss
                    ));
                }
                return Value::Null;
            }
            let body = txt_trim.trim_start_matches(['-', '+']);
            let neg = txt_trim.starts_with('-');
            if !body.is_empty()
                && body.chars().all(|c| c.is_ascii_digit() || c == '.')
                && body.matches('.').count() <= 1
                && body.split('.').next().map(|s| !s.is_empty() && s.len() <= 6).unwrap_or(false)
            {
                let mut sp = body.split('.');
                let intp = sp.next().unwrap_or("");
                let fracp = sp.next().unwrap_or("");
                let padded = format!("{:0>6}", intp);
                let hh: u32 = padded[0..2].parse().unwrap_or(0);
                let mm: u32 = padded[2..4].parse().unwrap_or(0);
                let ss: u32 = padded[4..6].parse().unwrap_or(0);
                if mm > 59 || ss > 59 || hh > 838 {
                    return Value::Null;
                }
                let frac_digits: String = fracp.chars().take(6).collect();
                let frac = if frac_digits.is_empty() {
                    String::new()
                } else {
                    let pad = format!("{:0<6}", frac_digits);
                    let t = pad.trim_end_matches('0');
                    if t.is_empty() { String::new() } else { format!(".{}", t) }
                };
                let frac = if hh == 838 && mm == 59 && ss == 59 { String::new() } else { frac };
                return Value::Str(format!(
                    "{}{:02}:{:02}:{:02}{}",
                    if neg { "-" } else { "" },
                    hh, mm, ss, frac
                ));
            }
            match crate::types::normalize_time(&txt) {
                Some(x) => Value::Str(x),
                None => Value::Null,
            }
        }
        DataType::VarChar(n) => {
            let s = v.to_text().unwrap_or_default();
            let trimmed = s.trim_end_matches(' ');
            let out: String = trimmed.chars().take(*n as usize).collect();
            Value::Str(out)
        }
        DataType::Text => Value::Str(v.to_text().unwrap_or_default()),
        DataType::Blob => Value::Bytes(match v {
            Value::Bytes(b) => b,
            Value::Str(s) => crate::types::encode_blob_string(&s),
            other => other.to_text().unwrap_or_default().into_bytes(),
        }),
    }
}

pub(crate) fn dedup_key(v: &Value) -> String {
    match v {
        Value::Null => "n:".to_string(),
        Value::Int(i) => format!("i:{}", i),
        Value::Double(d) => format!("d:{}", d.to_bits()),
        Value::Decimal(digits, scale) => {
            let mut d = *digits;
            let mut s = *scale;
            while s > 0 && d % 10 == 0 {
                d /= 10;
                s -= 1;
            }
            if d == 0 {
                s = 0;
            }
            format!("m{}:{}", s, d)
        }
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

pub(crate) fn eval_row_operand(
    access: &mut dyn TableAccess,
    session: &mut Session,
    e: &Expr,
    cols: &[Column],
    row: &[Value],
) -> SqlResult<Option<Vec<Value>>> {
    match e {
        Expr::Row(items) => {
            let mut vals = Vec::with_capacity(items.len());
            for it in items {
                match it {
                    Expr::Row(_) => {
                        let Some(inner) = eval_row_operand(access, session, it, cols, row)? else {
                            vals.push(Value::Null);
                            continue;
                        };
                        let enc: Vec<String> = inner.iter().map(dedup_key).collect();
                        vals.push(Value::Str(format!("__row:{}", enc.join(","))));
                    }
                    Expr::Subquery(_sel) => {
                        let sub = eval_row_operand(access, session, it, cols, row)?;
                        match sub {
                            Some(v) if v.len() == 1 => vals.push(v[0].clone()),
                            _ => return Err(MysqlError::new(1241, "21000", "Operand should contain 1 column(s)")),
                        }
                    }
                    other => vals.push(eval_expr(access, other, cols, row, session)?),
                }
            }
            Ok(Some(vals))
        }
        Expr::Subquery(sel) => {
            let _guard = OuterScopeGuard::push(cols, row);
            let (c, rows) = run_subquery_outcome(access, session, sel, &current_virtuals())?;
            if rows.len() > 1 {
                return Err(MysqlError::new(1242, "21000", "Subquery returns more than 1 row"));
            }
            let Some(r) = rows.into_iter().next() else {
                return Ok(None);
            };
            if r.len() != c.len() {
                return Ok(None);
            }
            Ok(Some(r))
        }
        other => Ok(Some(vec![eval_expr(access, other, cols, row, session)?])),
    }
}

pub(crate) fn compare_op<F>(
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
    let row_context = matches!(l, Expr::Row(_) | Expr::Subquery(_))
        || matches!(r, Expr::Row(_) | Expr::Subquery(_));
    if row_context {
        let lrow = eval_row_operand(access, session, l, cols, row)?;
        let rrow = eval_row_operand(access, session, r, cols, row)?;
        let Some(lrow) = lrow else { return Ok(Value::Null) };
        let Some(rrow) = rrow else { return Ok(Value::Null) };
        if lrow.len() != rrow.len() {
            return Err(MysqlError::new(
                1241,
                "21000",
                "Operand should contain 1 column(s)",
            ));
        }
        for (a, b) in lrow.iter().zip(rrow.iter()) {
            let an = matches!(a, Value::Str(s) if s.starts_with("__row:"));
            let bn = matches!(b, Value::Str(s) if s.starts_with("__row:"));
            if an != bn {
                return Err(MysqlError::new(
                    1241,
                    "21000",
                    "Operand should contain 1 column(s)",
                ));
            }
        }
        let mut saw_null = false;
        for (a, b) in lrow.iter().zip(rrow.iter()) {
            if a.is_null() || b.is_null() {
                if a.is_null() && b.is_null() {
                    saw_null = true;
                    continue;
                }
                return Ok(Value::Null);
            }
            match cmp_values(a, b) {
                Some(Ordering::Equal) => continue,
                Some(o) => return Ok(Value::Int(pred(o) as i64)),
                None => return Ok(Value::Null),
            }
        }
        if saw_null {
            // If all preceding pairs were also NULL/equal, MySQL row equality
            // with NULL yields NULL unless a definite difference was found.
            if lrow.iter().zip(rrow.iter()).all(|(a,b)| a.is_null() || b.is_null() || cmp_values(a,b)==Some(Ordering::Equal)) {
                return Ok(Value::Null);
            }
        }
        return Ok(Value::Int(pred(Ordering::Equal) as i64));
    }
    let lv = eval_expr(access, l, cols, row, session)?;
    let rv = eval_expr(access, r, cols, row, session)?;
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let lty = infer_type(l, cols);
    let rty = infer_type(r, cols);
    let temporal = |t: &DataType| matches!(t, DataType::Date | DataType::DateTime | DataType::Time);
    if temporal(&lty) || temporal(&rty) {
        if let (Some(ls), Some(rs)) = (lv.to_text(), rv.to_text()) {
            match (parse_datetime(&ls), parse_datetime(&rs)) {
                (Some(a), Some(b)) => return Ok(Value::Int(pred(a.cmp(&b)) as i64)),
                (None, _) if temporal(&lty) => {
                    return Err(MysqlError::new(
                        1292,
                        "22007",
                        format!("Incorrect datetime value: '{}'", ls),
                    ))
                }
                (_, None) if temporal(&rty) => {
                    return Err(MysqlError::new(
                        1292,
                        "22007",
                        format!("Incorrect datetime value: '{}'", rs),
                    ))
                }
                _ => {}
            }
        }
    }
    match cmp_values(&lv, &rv) {
        Some(o) => Ok(Value::Int(pred(o) as i64)),
        None => Ok(Value::Null),
    }
}

pub(crate) fn arith(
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

pub(crate) fn eval_func(
    access: &mut dyn TableAccess,
    name: &str,
    args: &[Expr],
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Value> {
    let lower_name = name.to_ascii_lowercase();
    if let Some(rest) = lower_name.strip_prefix("@@session.") {
        if matches!(rest, "innodb_autoinc_lock_mode" | "innodb_adaptive_hash_index") {
            return Err(MysqlError::new(
                1229,
                "HY000",
                format!("Variable '{}' is a GLOBAL variable", rest),
            ));
        }
    }
    if let Some(rest) = lower_name.strip_prefix("@@global.") {
        if rest == "transaction_isolation" || rest == "tx_isolation" {
            return Ok(session
                .system_vars
                .get("global_transaction_isolation")
                .cloned()
                .unwrap_or_else(|| Value::Str(session.isolation.as_mysql().to_string())));
        }
        if rest == "transaction_read_only" || rest == "tx_read_only" {
            return Ok(session
                .system_vars
                .get("global_transaction_read_only")
                .cloned()
                .unwrap_or(Value::Int(0)));
        }
    }
    let mut upper = name.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix("@@SESSION.") {
        upper = format!("@@{}", rest);
    } else if let Some(rest) = upper.strip_prefix("@@GLOBAL.") {
        upper = format!("@@{}", rest);
    } else if let Some(rest) = upper.strip_prefix("@@LOCAL.") {
        upper = format!("@@{}", rest);
    }
    if let Some(key) = upper.strip_prefix("@@") {
        if let Some(v) = session.system_vars.get(&key.to_ascii_lowercase()) {
            return Ok(v.clone());
        }
    }
    match upper.as_str() {
        "@@VERSION" => Ok(Value::Str(SERVER_VERSION.to_string())),
        "@@VERSION_COMMENT" => Ok(Value::Str(SERVER_VERSION_COMMENT.to_string())),
        "@@CHARACTER_SET_SERVER" | "@@CHARACTER_SET_CLIENT" | "@@CHARACTER_SET_CONNECTION"
        | "@@CHARACTER_SET_RESULTS" => Ok(Value::Str("utf8mb4".to_string())),
        "@@COLLATION_SERVER" | "@@COLLATION_CONNECTION" => Ok(Value::Str("utf8mb4_0900_bin".to_string())),
        "@@MAX_ALLOWED_PACKET" => Ok(Value::Int(1073741824)),
        "@@AUTOCOMMIT" => Ok(Value::Int(session.autocommit as i64)),
        "@@SQL_MODE" => Ok(Value::Str(session.sql_mode.clone())),
        "@@LOWER_CASE_TABLE_NAMES" => Ok(Value::Int(1)),
        "@@TRANSACTION_ISOLATION" | "@@TX_ISOLATION" => {
            Ok(Value::Str(session.isolation.as_mysql().to_string()))
        }
        "@@TRANSACTION_READ_ONLY" => {
            Ok(session.system_vars.get("transaction_read_only").cloned().unwrap_or(Value::Int(0)))
        }
        "@@INNODB_LOCK_WAIT_TIMEOUT" => Ok(Value::Int(session.lock_wait_timeout_secs as i64)),
        "@@HOSTNAME" => Ok(Value::Str("localhost".to_string())),
        "@@PORT" => Ok(Value::Int(3306)),
        "@@SERVER_ID" => Ok(Value::Int(1)),
        "@@WAIT_TIMEOUT" | "@@INTERACTIVE_TIMEOUT" | "@@NET_WRITE_TIMEOUT" | "@@NET_READ_TIMEOUT" => {
            Ok(Value::Int(28800))
        }
        "@@SQL_SELECT_LIMIT" => Ok(Value::Int(2147483647)),
        "@@TIME_ZONE" | "@@SYSTEM_TIME_ZONE" => Ok(Value::Str("UTC".to_string())),
        "@@INIT_CONNECT" | "@@SOCKET" | "@@DATADIR" | "@@BASEDIR" => Ok(Value::Str(String::new())),
        "@@QUERY_CACHE_SIZE" => Ok(Value::Int(0)),
        "@@AUTO_INCREMENT_INCREMENT" => Ok(Value::Int(1)),
        "@@SQL_AUTO_IS_NULL" => Ok(Value::Int(0)),
        "@@SQL_SAFE_UPDATES" => Ok(Value::Int(0)),
        "@@SQL_NOTES" => Ok(Value::Int(1)),
        "@@FOREIGN_KEY_CHECKS" => Ok(Value::Int(1)),
        "@@UNIQUE_CHECKS" => Ok(Value::Int(1)),
        "@@TX_READ_ONLY" => Ok(Value::Int(0)),
        "@@CHARACTER_SET_DATABASE" => Ok(Value::Str("utf8mb4".to_string())),
        "@@COLLATION_DATABASE" => Ok(Value::Str("utf8mb4_0900_bin".to_string())),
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
        "@@MAX_STATEMENT_TIME" => Ok(Value::Double(0.0)),
        "EXISTS" => {
            if let Some(Expr::Subquery(sel)) = args.first() {
                eval_exists_subquery(access, session, sel, cols, row)
            } else {
                Err(MysqlError::new(1064, "42000", "EXISTS requires a subquery"))
            }
        }
        n if n.starts_with("@@") => {
            let key = n.trim_start_matches('@').to_ascii_lowercase();
            if let Some(v) = session.system_vars.get(&key) {
                return Ok(v.clone());
            }
            let default = match key.as_str() {
                "join_complexity_limit" => Some(Value::Int(12)),
                "delayed_insert_limit" => Some(Value::Int(100)),
                "default_table_encryption" => Some(Value::Int(0)),
                "lc_messages" => Some(Value::Str(String::new())),
                "cte_max_recursion_depth" => Some(Value::Int(1000)),
                "innodb_autoinc_lock_mode" => Some(Value::Int(2)),
                "innodb_adaptive_hash_index" => Some(Value::Int(0)),
                "allow_ddl_in_prepared_statements" => Some(Value::Int(0)),
                "note_verbosity" => Some(Value::Int(1)),
                "lock_warnings" => Some(Value::Int(1)),
                _ => None,
            };
            match default {
                Some(v) => Ok(v),
                None => Err(MysqlError::new(
                    1193,
                    "HY000",
                    format!("Unknown system variable '{}'", n.trim_start_matches('@')),
                )),
            }
        }
        "VERSION" => Ok(Value::Str(SERVER_VERSION.to_string())),
        "DATABASE" | "SCHEMA" | "CURRENT_SCHEMA" => {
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
pub(crate) fn text_arg_val(
    access: &mut dyn TableAccess,
    args: &[Expr],
    idx: usize,
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Option<String>> {
    Ok(arg_value(access, args, idx, cols, row, session)?.to_text())
}

pub(crate) fn eval_scalar_fn(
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
        "TRIM_EXT" => {
            let mode = text_arg_val(access, args, 0, cols, row, session)?.unwrap_or_else(|| "BOTH".to_string()).to_uppercase();
            let rem = text_arg_val(access, args, 1, cols, row, session)?.unwrap_or_else(|| " ".to_string());
            let s = match text_arg_val(access, args, 2, cols, row, session)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let out = if rem.is_empty() {
                s
            } else {
                match mode.as_str() {
                    "LEADING" => s.trim_start_matches(&rem).to_string(),
                    "TRAILING" => s.trim_end_matches(&rem).to_string(),
                    _ => s.trim_start_matches(&rem).trim_end_matches(&rem).to_string(),
                }
            };
            Ok(Some(Value::Str(out)))
        }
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
        "CURTIME" | "CURRENT_TIME" => {
            let fsp = args
                .first()
                .and_then(|e| match e {
                    Expr::Lit(Value::Int(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(0)
                .clamp(0, 6) as usize;
            let mut t = now_time_string();
            if fsp > 0 {
                let frac = format!("{:06}", 0);
                t.push('.');
                t.push_str(&frac[..fsp]);
            }
            Ok(Some(Value::Str(t)))
        }
        "YEAR" | "MONTH" | "DAY" | "DAYOFMONTH" | "HOUR" | "MINUTE" | "SECOND" => {
            let text = match text_arg_val(access, args, 0, cols, row, session)? {
                Some(t) => t,
                None => return Ok(Some(Value::Null)),
            };
            let parts = match parse_datetime(&text) {
                Some(p) => p,
                None => {
                    if text.starts_with("0000-00-00")
                        || text == "0"
                        || text.eq_ignore_ascii_case("false")
                    {
                        return Ok(Some(Value::Int(0)));
                    }
                    return Ok(Some(Value::Null));
                }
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
                _ => return eval_extra_scalar_fn(access, &upper, args, cols, row, session),
            };
            let sign = if upper.contains("SUB") { -1 } else { 1 };
            let parts = match parse_datetime(&base) {
                Some(p) => p,
                None => return Ok(Some(Value::Null)),
            };
            let had_time = base.contains(' ') || base.contains('T');
            let time_only = base.contains(':') && !base.contains('-') && !base.contains('/');
            let shifted = add_interval(parts, sign * amount, &unit);
            // a DATE input stays a DATE unless the interval is sub-day
            let out: String = if time_only {
                shifted.chars().skip(11).collect()
            } else if !had_time && !matches!(unit.as_str(), "HOUR" | "MINUTE" | "SECOND") {
                shifted.chars().take(10).collect()
            } else {
                shifted
            };
            if !time_only {
                let ytxt = out.split('-').next().unwrap_or("");
                if out.starts_with('-') || ytxt.len() > 4 || ytxt.parse::<i64>().map(|y| y > 9999).unwrap_or(true) {
                    return Ok(Some(Value::Null));
                }
            }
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
        "IF" => {
            let cond = arg_value(access, args, 0, cols, row, session)?;
            if cond.truthy() {
                Ok(Some(arg_value(access, args, 1, cols, row, session)?))
            } else {
                Ok(Some(arg_value(access, args, 2, cols, row, session)?))
            }
        }
        "ANY_VALUE" => Ok(Some(arg_value(access, args, 0, cols, row, session)?)),
        "DATE" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            if v.is_null() { return Ok(Some(Value::Null)); }
            let text = v.to_text().unwrap_or_default();
            Ok(Some(match crate::types::normalize_date(&text) {
                Some(d) => Value::Str(d),
                None => Value::Null,
            }))
        }
        "TIME" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            if v.is_null() { return Ok(Some(Value::Null)); }
            if let Value::Int(_) | Value::Double(_) | Value::Decimal(_, _) = &v {
                let txt = v.to_text().unwrap_or_default();
                let (int_part, frac_part) = match txt.split_once('.') {
                    Some((a, b)) => (a.to_string(), b.to_string()),
                    None => (txt.clone(), String::new()),
                };
                let n: i64 = int_part.parse().unwrap_or(0);
                let neg = n < 0 || int_part.starts_with('-');
                let a = n.abs();
                let hh = (a / 10000) % 1000;
                let mm = (a / 100) % 100;
                let ss = a % 100;
                if mm <= 59 && ss <= 59 && hh <= 838 {
                    let frac = if frac_part.is_empty() {
                        String::new()
                    } else {
                        let digs: String = frac_part.chars().take(6).collect();
                        let pad = format!("{:0<6}", digs);
                        let t = pad.trim_end_matches('0');
                        if t.is_empty() { String::new() } else { format!(".{}", t) }
                    };
                    return Ok(Some(Value::Str(format!(
                        "{}{:02}:{:02}:{:02}{}",
                        if neg { "-" } else { "" },
                        hh, mm, ss, frac
                    ))));
                }
            }
            let text = v.to_text().unwrap_or_default();
            if let Some(t) = crate::types::normalize_time(&text) {
                return Ok(Some(Value::Str(t)));
            }
            if let Some(p) = parse_datetime(&text) {
                return Ok(Some(Value::Str(format!("{:02}:{:02}:{:02}", p.3, p.4, p.5))));
            }
            Ok(Some(Value::Str("00:00:00".to_string())))
        }
        "STR_TO_DATE" => {
            let input = match text_arg_val(access, args, 0, cols, row, session)? { Some(s) => s, None => return Ok(Some(Value::Null)) };
            let fmt = match text_arg_val(access, args, 1, cols, row, session)? { Some(s) => s, None => return Ok(Some(Value::Null)) };
            Ok(Some(match helpers_str_to_date(&input, &fmt) {
                Some((_, _, out)) => Value::Str(out),
                None => Value::Null,
            }))
        }
        "UNIX_TIMESTAMP" => {
            if args.is_empty() {
                let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                return Ok(Some(Value::Int(secs)));
            }
            let v = arg_value(access, args, 0, cols, row, session)?;
            if v.is_null() { return Ok(Some(Value::Null)); }
            let text = v.to_text().unwrap_or_default();
            Ok(Some(match parse_datetime(&text) {
                Some(p) => {
                    let days = days_from_civil(p.0, p.1, p.2);
                    Value::Int(days * 86400 + p.3 as i64 * 3600 + p.4 as i64 * 60 + p.5 as i64)
                }
                None => Value::Int(0),
            }))
        }
        "FROM_UNIXTIME" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            if v.is_null() { return Ok(Some(Value::Null)); }
            let secs = v.as_i64().unwrap_or_else(|| v.as_f64().unwrap_or(0.0) as i64);
            let days = secs.div_euclid(86400);
            let rem = secs.rem_euclid(86400);
            let (y, m, d) = civil_from_days(days);
            let parts = (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32);
            let fmt = if args.len() > 1 {
                text_arg_val(access, args, 1, cols, row, session)?
            } else { None };
            let out = match fmt {
                Some(f) => format_datetime(parts, &f),
                None => format_parts(parts),
            };
            Ok(Some(Value::Str(out)))
        }
        "UTC_TIMESTAMP" => Ok(Some(Value::Str(now_string()))),
        "GREATEST" | "LEAST" => {
            if args.is_empty() { return Ok(Some(Value::Null)); }
            let mut vals: Vec<Value> = Vec::with_capacity(args.len());
            for i in 0..args.len() {
                let v = arg_value(access, args, i, cols, row, session)?;
                if v.is_null() { return Ok(Some(Value::Null)); }
                vals.push(v);
            }
            let has_text = vals.iter().any(|v| matches!(v, Value::Str(_) | Value::Bytes(_)));
            let has_num = vals.iter().any(|v| matches!(v, Value::Int(_) | Value::Double(_) | Value::Decimal(..)));
            if has_text && has_num {
                let texts: Vec<String> = vals.iter().map(|v| v.to_text().unwrap_or_default()).collect();
                let pick = if upper == "GREATEST" { texts.iter().max() } else { texts.iter().min() };
                return Ok(Some(Value::Str(pick.cloned().unwrap_or_default())));
            }
            let mut best: Option<Value> = None;
            for v in vals {
                best = Some(match best {
                    None => v,
                    Some(b) => {
                        let ord = cmp_values(&v, &b).unwrap_or(Ordering::Equal);
                        if (upper == "GREATEST" && ord == Ordering::Greater)
                            || (upper == "LEAST" && ord == Ordering::Less)
                        { v } else { b }
                    }
                });
            }
            Ok(best)
        }
        "LOCATE" | "POSITION" | "INSTR" => {
            let (needle, hay, pos) = if upper == "INSTR" {
                let h = text_arg_val(access, args, 0, cols, row, session)?;
                let n = text_arg_val(access, args, 1, cols, row, session)?;
                (n, h, 1i64)
            } else {
                let n = text_arg_val(access, args, 0, cols, row, session)?;
                let h = text_arg_val(access, args, 1, cols, row, session)?;
                let p = if args.len() > 2 { arg_value(access, args, 2, cols, row, session)?.as_i64().unwrap_or(1) } else { 1 };
                (n, h, p)
            };
            match (needle, hay) {
                (Some(n), Some(h)) => {
                    let start = pos.max(1) as usize;
                    let hc: Vec<char> = h.chars().collect();
                    let nc: Vec<char> = n.chars().collect();
                    if start > hc.len() + 1 { return Ok(Some(Value::Int(0))); }
                    let mut found = 0i64;
                    if nc.is_empty() { found = start as i64; }
                    else {
                        for i in (start - 1)..hc.len() {
                            if i + nc.len() <= hc.len() && hc[i..i + nc.len()] == nc[..] {
                                found = i as i64 + 1;
                                break;
                            }
                        }
                    }
                    Ok(Some(Value::Int(found)))
                }
                _ => Ok(Some(Value::Null)),
            }
        }
        "INSERT" => {
            let s_val = arg_value(access, args, 0, cols, row, session)?;
            let pos_val = arg_value(access, args, 1, cols, row, session)?;
            let len_val = arg_value(access, args, 2, cols, row, session)?;
            let ns_val = arg_value(access, args, 3, cols, row, session)?;
            if s_val.is_null() || pos_val.is_null() || len_val.is_null() || ns_val.is_null() {
                return Ok(Some(Value::Null));
            }
            let s = s_val.to_text().unwrap_or_default();
            let pos = pos_val.as_i64().unwrap_or(1);
            let raw_len = len_val.as_i64().unwrap_or(0);
            let ns = ns_val.to_text().unwrap_or_default();
            let chars: Vec<char> = s.chars().collect();
            if pos < 1 || pos as usize > chars.len() {
                return Ok(Some(Value::Str(s)));
            }
            let start = (pos - 1) as usize;
            let mut out: String = chars[..start].iter().collect();
            out.push_str(&ns);
            let end = if raw_len < 0 {
                chars.len()
            } else if raw_len == 0 {
                start
            } else {
                (start + raw_len as usize).min(chars.len())
            };
            out.extend(chars[end..].iter());
            Ok(Some(Value::Str(out)))
        }
        "TRUNCATE" => {
            if args.len() != 2 {
                return Err(MysqlError::new(
                    1582,
                    "42000",
                    "Incorrect parameter count in the call to native function 'TRUNCATE'",
                ));
            }
            let x = arg_value(access, args, 0, cols, row, session)?;
            let dval = arg_value(access, args, 1, cols, row, session)?;
            if x.is_null() || dval.is_null() {
                return Ok(Some(Value::Null));
            }
            let precision = match &dval {
                Value::Int(i) => *i,
                Value::Double(f) => f.round() as i64,
                Value::Decimal(d, s) => crate::types::decimal_f64(*d, *s).round() as i64,
                Value::Str(s) => {
                    let t = s.trim_start();
                    let mut end = 0usize;
                    let bytes = t.as_bytes();
                    if end < bytes.len() && (bytes[end] == b'-' || bytes[end] == b'+') {
                        end += 1;
                    }
                    while end < bytes.len() && bytes[end].is_ascii_digit() {
                        end += 1;
                    }
                    if end < bytes.len() && bytes[end] == b'.' {
                        end += 1;
                        while end < bytes.len() && bytes[end].is_ascii_digit() {
                            end += 1;
                        }
                    }
                    t[..end].parse::<f64>().map(|f| f.round() as i64).unwrap_or(0)
                }
                _ => 0,
            };
            match &x {
                Value::Decimal(digits, scale) => {
                    let scale = *scale as i64;
                    if precision >= 0 {
                        let target = precision.min(scale).min(30) as u32;
                        let diff = (scale - target as i64).max(0) as i64;
                        let mut div = 1i128;
                        for _ in 0..diff.min(38) {
                            div = div.saturating_mul(10);
                        }
                        let t = *digits / div;
                        if t == 0 {
                            Ok(Some(Value::Str(crate::types::format_decimal(0, target as u8))))
                        } else {
                            Ok(Some(Value::Str(crate::types::format_decimal(t, target as u8))))
                        }
                    } else {
                        let p = (-precision).min(38) as i64;
                        let mut mul = 1i128;
                        for _ in 0..p {
                            mul = mul.saturating_mul(10);
                        }
                        let mut val = *digits / mul;
                        let rem = val % mul;
                        if rem != 0 {
                            // trunc toward zero at the requested negative scale
                            val = (val / mul) * mul;
                        } else {
                            val = (val / mul) * mul;
                        }
                        let _ = val;
                        let factor = 10i128.checked_pow(p as u32);
                        let out = match factor {
                            Some(f) if f > 0 => {
                                let scaled = *digits / 10i128.saturating_pow(scale as u32);
                                let unit = 10i128.saturating_pow(p as u32);
                                (scaled / unit) * unit
                            }
                            _ => 0,
                        };
                        Ok(Some(Value::Str(format!("{}", out))))
                    }
                }
                Value::Int(i) => {
                    if precision >= 0 {
                        Ok(Some(Value::Int(*i)))
                    } else {
                        let p = (-precision).min(30) as u32;
                        let factor = 10i64.saturating_pow(p);
                        let out = if factor == 0 { 0 } else { (*i / factor) * factor };
                        Ok(Some(Value::Int(out)))
                    }
                }
                Value::Str(s) => {
                    let t = s.trim_start();
                    let mut end = 0usize;
                    let bytes = t.as_bytes();
                    if end < bytes.len() && (bytes[end] == b'-' || bytes[end] == b'+') {
                        end += 1;
                    }
                    let mut seen_dot = false;
                    while end < bytes.len() {
                        let c = bytes[end];
                        if c.is_ascii_digit() {
                            end += 1;
                        } else if c == b'.' && !seen_dot {
                            seen_dot = true;
                            end += 1;
                        } else {
                            break;
                        }
                    }
                    let base: f64 = t[..end].parse().unwrap_or(0.0);
                    let factor = 10f64.powi(precision.clamp(-300, 300) as i32);
                    let out = if precision >= 0 {
                        (base * factor).trunc() / factor
                    } else {
                        (base / (-factor)).trunc() * (-factor)
                    };
                    Ok(Some(Value::Double(out)))
                }
                _ => {
                    let xf = x.as_f64().unwrap_or(0.0);
                    if xf.abs() >= 1e100 || !xf.is_finite() {
                        let factor = 10f64.powi(precision.clamp(-300, 300) as i32);
                        let out = if precision >= 0 {
                            (xf * factor).trunc() / factor
                        } else {
                            (xf / (-factor)).trunc() * (-factor)
                        };
                        return Ok(Some(Value::Double(out)));
                    }
                    let p = precision;
                    let scale = p.clamp(0, 30) as usize;
                    let factor = 10f64.powi(p.clamp(-300, 300) as i32);
                    let out = if p >= 0 {
                        (xf * factor).trunc() / factor
                    } else {
                        (xf / (-factor)).trunc() * (-factor)
                    };
                    if p >= 0 {
                        let mut text = format!("{:.*}", scale, out);
                        if text.contains('.') {
                            while text.ends_with('0') {
                                text.pop();
                            }
                            if text.ends_with('.') {
                                text.pop();
                            }
                        }
                        if text == "-0" {
                            text = "0".to_string();
                        }
                        Ok(Some(Value::Str(text)))
                    } else {
                        Ok(Some(Value::Str(format!("{}", out as i64))))
                    }
                }
            }
        }
        "HEX" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            Ok(Some(match v {
                Value::Null => Value::Null,
                Value::Int(i) => Value::Str(format!("{:X}", i as u64)),
                Value::Bytes(b) => {
                    let mut out = String::with_capacity(b.len() * 2);
                    for x in b { out.push_str(&format!("{:02X}", x)); }
                    Value::Str(out)
                }
                other => {
                    let b = other.to_text().unwrap_or_default().into_bytes();
                    let mut out = String::with_capacity(b.len() * 2);
                    for x in b { out.push_str(&format!("{:02X}", x)); }
                    Value::Str(out)
                }
            }))
        }
        "OCT" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            Ok(Some(match v {
                Value::Null => Value::Null,
                Value::Int(i) => Value::Str(format!("{:o}", i)),
                other => Value::Str(format!("{:o}", other.as_i64().unwrap_or(0))),
            }))
        }
        "SIGN" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            Ok(Some(if v.is_null() { Value::Null } else {
                let f = v.as_f64().unwrap_or(0.0);
                Value::Int(if f > 0.0 { 1 } else if f < 0.0 { -1 } else { 0 })
            }))
        }
        "MAKE_SET" => {
            let bv = arg_value(access, args, 0, cols, row, session)?;
            if bv.is_null() {
                return Ok(Some(Value::Null));
            }
            let bits = numeric_round_i64(&bv);
            let mut parts = Vec::new();
            for i in 1..args.len() {
                if (bits >> (i - 1)) & 1 == 1 {
                    if let Some(s) = text_arg_val(access, args, i, cols, row, session)? {
                        parts.push(s);
                    }
                }
            }
            Ok(Some(Value::Str(parts.join(","))))
        }
        "EXPORT_SET" => {
            let bv = arg_value(access, args, 0, cols, row, session)?;
            if bv.is_null() {
                return Ok(Some(Value::Null));
            }
            let bits = numeric_round_i64(&bv);
            let on = match text_arg_val(access, args, 1, cols, row, session)? {
                Some(v) => v,
                None => return Ok(Some(Value::Null)),
            };
            let off = match text_arg_val(access, args, 2, cols, row, session)? {
                Some(v) => v,
                None => return Ok(Some(Value::Null)),
            };
            let sep = if args.len() > 3 {
                match text_arg_val(access, args, 3, cols, row, session)? {
                    Some(v) => v,
                    None => return Ok(Some(Value::Null)),
                }
            } else {
                ",".to_string()
            };
            let nbits = if args.len() > 4 {
                let nv = arg_value(access, args, 4, cols, row, session)?;
                if nv.is_null() {
                    return Ok(Some(Value::Null));
                }
                nv.as_i64().unwrap_or(64).max(0) as usize
            } else {
                64
            };
            let mut parts = Vec::new();
            for i in 0..nbits {
                let bit = if i < 64 { (bits >> i) & 1 } else { 0 };
                parts.push(if bit == 1 { on.clone() } else { off.clone() });
            }
            Ok(Some(Value::Str(parts.join(&sep))))
        }
        "FROM_BASE64" => {
            let s = match text_arg_val(access, args, 0, cols, row, session)? { Some(s) => s, None => return Ok(Some(Value::Null)) };
            Ok(Some(match helpers_b64_decode(&s) {
                Some(b) => Value::Bytes(b),
                None => Value::Null,
            }))
        }
        "TO_BASE64" => {
            let v = arg_value(access, args, 0, cols, row, session)?;
            if v.is_null() { return Ok(Some(Value::Null)); }
            let b = match &v {
                Value::Bytes(b) => b.clone(),
                other => other.to_text().unwrap_or_default().into_bytes(),
            };
            Ok(Some(Value::Str(helpers_b64_encode(&b))))
        }
        _ => eval_extra_scalar_fn(access, &upper, args, cols, row, session),
    }
}

fn weekday_index(y: i64, m: u32, d: u32) -> i64 {
    // Monday=0..Sunday=6
    (days_from_civil(y, m, d) + 3).rem_euclid(7)
}

fn eval_extra_scalar_fn(
    access: &mut dyn TableAccess,
    upper: &str,
    args: &[Expr],
    cols: &[Column],
    row: &[Value],
    session: &mut Session,
) -> SqlResult<Option<Value>> {
    if args.is_empty()
        && matches!(
            upper,
            "JSON_ARRAY_APPEND" | "JSON_ARRAY_INSERT" | "JSON_CONTAINS" | "JSON_CONTAINS_PATH"
                | "JSON_INSERT" | "JSON_MERGE" | "JSON_MERGE_PATCH" | "JSON_MERGE_PRESERVE"
                | "JSON_REMOVE" | "JSON_REPLACE" | "JSON_SEARCH" | "JSON_SET" | "JSON_VALUE"
                | "JSON_KEYS" | "JSON_LENGTH" | "JSON_DEPTH" | "JSON_TYPE" | "JSON_VALID"
                | "JSON_QUOTE" | "JSON_UNQUOTE" | "JSON_EXTRACT" | "JSON_OVERLAPS"
        )
    {
        return Err(MysqlError::new(
            1582,
            "42000",
            format!("Incorrect parameter count in the call to native function '{}'", upper.to_ascii_lowercase()),
        ));
    }
    macro_rules! av {
        ($i:expr) => {
            arg_value(access, args, $i, cols, row, session)
        };
    }
    macro_rules! tv {
        ($i:expr) => {
            text_arg_val(access, args, $i, cols, row, session)
        };
    }
    match upper {
        "PI" => Ok(Some(Value::Double(std::f64::consts::PI))),
        "SIN" | "COS" | "TAN" | "ASIN" | "ACOS" | "ATAN" | "COT" | "DEGREES" | "RADIANS"
        | "EXP" | "LN" | "LOG2" | "LOG10" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let x = v.as_f64().unwrap_or(0.0);
            let out = match upper {
                "SIN" => x.sin(),
                "COS" => x.cos(),
                "TAN" => x.tan(),
                "ASIN" => x.asin(),
                "ACOS" => x.acos(),
                "ATAN" => x.atan(),
                "COT" => 1.0 / x.tan(),
                "DEGREES" => x.to_degrees(),
                "RADIANS" => x.to_radians(),
                "EXP" => x.exp(),
                "LN" => x.ln(),
                "LOG2" => x.log2(),
                _ => x.log10(),
            };
            Ok(Some(Value::Double(out)))
        }
        "LOG" => {
            let a = av!(0)?;
            if a.is_null() {
                return Ok(Some(Value::Null));
            }
            let b = if args.len() > 1 { av!(1)? } else { Value::Null };
            let out = if args.len() > 1 {
                if b.is_null() {
                    return Ok(Some(Value::Null));
                }
                b.as_f64().unwrap_or(1.0).ln() / a.as_f64().unwrap_or(10.0).ln()
            } else {
                a.as_f64().unwrap_or(0.0).ln()
            };
            Ok(Some(Value::Double(out)))
        }
        "BIT_LENGTH" => Ok(Some(match av!(0)? {
            Value::Null => Value::Null,
            Value::Bytes(b) => Value::Int((b.len() * 8) as i64),
            v => Value::Int((v.to_text().unwrap_or_default().len() * 8) as i64),
        })),
        "SUBSTRING_INDEX" => {
            let (s, d, n) = match (tv!(0)?, tv!(1)?, av!(2)?) {
                (Some(s), Some(d), v) if !v.is_null() => (s, d, v.as_i64().unwrap_or(0)),
                _ => return Ok(Some(Value::Null)),
            };
            if d.is_empty() || n == 0 {
                return Ok(Some(Value::Str(String::new())));
            }
            let parts: Vec<&str> = s.split(&d).collect();
            let out = if n > 0 {
                parts.into_iter().take(n as usize).collect::<Vec<_>>().join(&d)
            } else {
                let k = (-n) as usize;
                let start = parts.len().saturating_sub(k);
                parts[start..].join(&d)
            };
            Ok(Some(Value::Str(out)))
        }
        "CONV" => {
            let (v, from, to) = match (tv!(0)?, av!(1)?, av!(2)?) {
                (Some(v), f, t) if !f.is_null() && !t.is_null() => {
                    (v, f.as_i64().unwrap_or(10), t.as_i64().unwrap_or(10))
                }
                _ => return Ok(Some(Value::Null)),
            };
            let fb = from.clamp(2, 36) as u32;
            let tb = to.clamp(2, 36) as u32;
            let txt = v.trim();
            let neg = txt.starts_with('-');
            let mut acc: i64 = 0;
            let mut any = false;
            for ch in txt.trim_start_matches(['-', '+']).chars() {
                if let Some(d) = ch.to_digit(fb) {
                    acc = acc.wrapping_mul(fb as i64).wrapping_add(d as i64);
                    any = true;
                } else {
                    break;
                }
            }
            if !any {
                return Ok(Some(Value::Str("0".to_string())));
            }
            if neg {
                acc = -acc;
            }
            let out = if tb == 16 {
                format!("{:X}", acc.unsigned_abs())
            } else if tb == 10 {
                acc.to_string()
            } else {
                let mut x = acc.unsigned_abs();
                let mut buf = Vec::new();
                if x == 0 {
                    buf.push('0');
                }
                const D: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
                while x > 0 {
                    buf.push(D[(x % tb as u64) as usize] as char);
                    x /= tb as u64;
                }
                buf.iter().rev().collect::<String>()
            };
            Ok(Some(Value::Str(if neg && acc != 0 { format!("-{}", out) } else { out })))
        }
        "FORMAT" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let decimals = av!(1)?;
            if decimals.is_null() {
                return Ok(Some(Value::Null));
            }
            let dec = decimals.as_i64().unwrap_or(0).clamp(0, 30) as usize;
            let loc = tv!(2)?.unwrap_or_default();
            let mut x = v.as_f64().unwrap_or(0.0);
            let neg = x < 0.0;
            if neg {
                x = -x;
            }
            let s = format!("{:.*}", dec, x);
            let (ip, fp) = match s.split_once('.') {
                Some((a, b)) => (a.to_string(), Some(b.to_string())),
                None => (s, None),
            };
            let sep = if loc == "da_DK" { '.' } else { ',' };
            let dec_sep = if loc == "da_DK" { ',' } else { '.' };
            let mut grouped = String::new();
            for (i, ch) in ip.chars().rev().enumerate() {
                if i > 0 && i % 3 == 0 {
                    grouped.push(sep);
                }
                grouped.push(ch);
            }
            let ip: String = grouped.chars().rev().collect();
            let mut out = String::new();
            if neg && x != 0.0 {
                out.push('-');
            }
            out.push_str(&ip);
            if let Some(fp) = fp {
                out.push(dec_sep);
                out.push_str(&fp);
            }
            Ok(Some(Value::Str(out)))
        }
        "CHAR" => {
            let mut bytes = Vec::new();
            for i in 0..args.len() {
                let v = av!(i)?;
                if v.is_null() {
                    continue;
                }
                let n = v.as_i64().unwrap_or(0);
                bytes.push((n & 0xff) as u8);
            }
            Ok(Some(Value::Bytes(bytes)))
        }
        "UNHEX" => {
            let s = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            Ok(Some(match crate::sql::parser::decode_hex(&s) {
                Some(b) => Value::Bytes(b),
                None => Value::Null,
            }))
        }
        "SPACE" => {
            let n = av!(0)?;
            if n.is_null() {
                return Ok(Some(Value::Null));
            }
            let k = n.as_i64().unwrap_or(0).clamp(0, 65535) as usize;
            Ok(Some(Value::Str(" ".repeat(k))))
        }
        "REPEAT" => {
            let (s, n) = match (tv!(0)?, av!(1)?) {
                (Some(s), n) if !n.is_null() => (s, n.as_i64().unwrap_or(0).clamp(0, 65535) as usize),
                _ => return Ok(Some(Value::Null)),
            };
            Ok(Some(Value::Str(s.repeat(n))))
        }
        "REVERSE" => Ok(Some(match tv!(0)? {
            Some(s) => Value::Str(s.chars().rev().collect()),
            None => Value::Null,
        })),
        "FIND_IN_SET" => {
            let (needle, hay) = match (tv!(0)?, tv!(1)?) {
                (Some(a), Some(b)) => (a, b),
                _ => return Ok(Some(Value::Null)),
            };
            let pos = hay.split(',').position(|x| x == needle);
            Ok(Some(Value::Int(pos.map(|i| i as i64 + 1).unwrap_or(0))))
        }
        "STRCMP" => {
            let (a, b) = match (tv!(0)?, tv!(1)?) {
                (Some(a), Some(b)) => (a, b),
                _ => return Ok(Some(Value::Null)),
            };
            Ok(Some(Value::Int(if a < b { -1 } else if a > b { 1 } else { 0 })))
        }
        "QUOTE" => {
            let s = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Str("NULL".to_string()))),
            };
            let mut out = String::from("'");
            for ch in s.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '\'' => out.push_str("\\'"),
                    '\0' => out.push_str("\\0"),
                    '\u{1a}' => out.push_str("\\Z"),
                    c => out.push(c),
                }
            }
            out.push('\'');
            Ok(Some(Value::Str(out)))
        }
        "INET_ATON" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let bytes: Vec<u8> = match &v {
                Value::Bytes(b) => b.clone(),
                other => other.to_text().unwrap_or_default().into_bytes(),
            };
            if let Ok(s) = std::str::from_utf8(&bytes) {
                let parts: Vec<&str> = s.split('.').collect();
                if parts.len() == 4 {
                    let mut nums = [0u32; 4];
                    let mut ok = true;
                    for (i, p) in parts.iter().enumerate() {
                        match p.parse::<u32>() {
                            Ok(n) if n <= 255 => nums[i] = n,
                            _ => ok = false,
                        }
                    }
                    if ok {
                        let n = (nums[0] << 24) | (nums[1] << 16) | (nums[2] << 8) | nums[3];
                        return Ok(Some(Value::Int(n as i64)));
                    }
                }
            }
            Ok(Some(Value::Null))
        }
        "INET_NTOA" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let n = v.as_i64().unwrap_or(0);
            if !(0..=0xffff_ffff).contains(&n) {
                return Ok(Some(Value::Null));
            }
            let n = n as u32;
            Ok(Some(Value::Str(format!(
                "{}.{}.{}.{}",
                (n >> 24) & 255,
                (n >> 16) & 255,
                (n >> 8) & 255,
                n & 255
            ))))
        }
        "INET6_ATON" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let txt = match &v {
                Value::Bytes(b) => match std::str::from_utf8(b) {
                    Ok(s) => s.to_string(),
                    Err(_) => return Ok(Some(Value::Null)),
                },
                other => other.to_text().unwrap_or_default(),
            };
            if let Ok(ip) = txt.parse::<std::net::Ipv6Addr>() {
                return Ok(Some(Value::Bytes(ip.octets().to_vec())));
            }
            if let Ok(ip) = txt.parse::<std::net::Ipv4Addr>() {
                return Ok(Some(Value::Bytes(ip.octets().to_vec())));
            }
            Ok(Some(Value::Null))
        }
        "INET6_NTOA" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(bytes) = v.as_bytes() else {
                return Ok(Some(Value::Null));
            };
            if bytes.len() == 4 {
                return Ok(Some(Value::Str(format!(
                    "{}.{}.{}.{}",
                    bytes[0], bytes[1], bytes[2], bytes[3]
                ))));
            }
            if bytes.len() != 16 {
                return Ok(Some(Value::Null));
            }
            let mut arr = [0u8; 16];
            arr.copy_from_slice(bytes);
            Ok(Some(Value::Str(std::net::Ipv6Addr::from(arr).to_string())))
        }
        "IS_IPV4" => {
            let txt = tv!(0)?.unwrap_or_default();
            let ok = txt
                .split('.')
                .count()
                == 4
                && txt.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && p.parse::<u32>().map(|n| n <= 255).unwrap_or(false));
            Ok(Some(Value::Int(ok as i64)))
        }
        "IS_IPV6" => {
            let txt = tv!(0)?.unwrap_or_default();
            Ok(Some(Value::Int(txt.parse::<std::net::Ipv6Addr>().is_ok() as i64)))
        }
        "IS_IPV4_COMPAT" | "IS_IPV4_MAPPED" => {
            let v = av!(0)?;
            let Some(b) = v.as_bytes() else {
                return Ok(Some(Value::Null));
            };
            if b.len() == 4 {
                return Ok(Some(Value::Int(0)));
            }
            if b.len() != 16 {
                return Ok(Some(Value::Null));
            }
            let zero10 = b[..10].iter().all(|x| *x == 0);
            let prefix = if upper == "IS_IPV4_MAPPED" {
                zero10 && b[10] == 0xff && b[11] == 0xff
            } else {
                zero10 && b[10] == 0 && b[11] == 0
            };
            Ok(Some(Value::Int(prefix as i64)))
        }
        "INTERVAL" => Err(MysqlError::new(
            1064,
            "42000",
            "Invalid use of INTERVAL",
        )),
        "JSON_UNQUOTE" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let txt = v.to_text().unwrap_or_default();
            let trimmed = txt.trim();
            if trimmed.starts_with('"') {
                if let Ok(s) = serde_json::from_str::<String>(trimmed) {
                    return Ok(Some(Value::Str(s)));
                }
            }
            Ok(Some(Value::Str(txt)))
        }
        "JSON_QUOTE" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let txt = v.to_text().unwrap_or_default();
            Ok(Some(Value::Str(
                serde_json::to_string(&serde_json::Value::String(txt)).unwrap_or_else(|_| "\"\"".to_string()),
            )))
        }
        "JSON_VALID" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let txt = v.to_text().unwrap_or_default();
            Ok(Some(Value::Int(serde_json::from_str::<serde_json::Value>(&txt).is_ok() as i64)))
        }
        "JSON_TYPE" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let txt = v.to_text().unwrap_or_default();
            let parsed: serde_json::Value = match serde_json::from_str(&txt) {
                Ok(p) => p,
                Err(_) => {
                    // JSON_EXTRACT unwraps scalar strings for text protocol
                    // compatibility; a non-empty unquoted scalar is a STRING.
                    if !txt.is_empty() && !txt.starts_with(['{', '[']) {
                        return Ok(Some(Value::Str("STRING".to_string())));
                    }
                    return Ok(Some(Value::Null));
                }
            };
            let t = match parsed {
                serde_json::Value::Null => "NULL",
                serde_json::Value::Bool(_) => "BOOLEAN",
                serde_json::Value::Number(n) => {
                    if n.is_f64() && !n.is_i64() && !n.is_u64() { "DOUBLE" } else { "INTEGER" }
                }
                serde_json::Value::String(_) => "STRING",
                serde_json::Value::Array(_) => "ARRAY",
                serde_json::Value::Object(_) => "OBJECT",
            };
            Ok(Some(Value::Str(t.to_string())))
        }
        "JSON_EXTRACT" => {
            let base = av!(0)?;
            if base.is_null() {
                return Ok(Some(Value::Null));
            }
            let base_txt = base.to_text().unwrap_or_default();
            let root: serde_json::Value = match serde_json::from_str(&base_txt) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            if args.len() < 2 {
                return Ok(Some(Value::Str(serde_json::to_string(&root).unwrap_or_default())));
            }
            let mut got: Vec<serde_json::Value> = Vec::new();
            for i in 1..args.len() {
                let p = tv!(i)?.unwrap_or_default();
                let Some(v) = json_path_get(&root, &p) else {
                    continue;
                };
                got.push(v.clone());
            }
            if got.is_empty() {
                return Ok(Some(Value::Null));
            }
            if args.len() == 2 {
                let v = &got[0];
                let out = match v {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Null => "null".to_string(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                Ok(Some(Value::Str(out)))
            } else {
                let arr = serde_json::Value::Array(got);
                Ok(Some(Value::Str(serde_json::to_string(&arr).unwrap_or_default())))
            }
        }
        "JSON_CONTAINS" => {
            let target = av!(0)?;
            let cand = av!(1)?;
            if target.is_null() || cand.is_null() {
                return Ok(Some(Value::Null));
            }
            let root: serde_json::Value = match serde_json::from_str(&target.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            let c: serde_json::Value = match serde_json::from_str(&cand.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            let path = if args.len() > 2 { tv!(2)?.unwrap_or_else(|| "$".to_string()) } else { "$".to_string() };
            let sub = json_path_get(&root, &path).unwrap_or(&root);
            Ok(Some(Value::Int(json_contains(sub, &c) as i64)))
        }
        "JSON_OVERLAPS" => {
            let a = av!(0)?;
            let b = av!(1)?;
            if a.is_null() || b.is_null() {
                return Ok(Some(Value::Null));
            }
            let avj: serde_json::Value = match serde_json::from_str(&a.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            let bvj: serde_json::Value = match serde_json::from_str(&b.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            Ok(Some(Value::Int(json_overlaps(&avj, &bvj) as i64)))
        }
        "JSON_LENGTH" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let root: serde_json::Value = match serde_json::from_str(&v.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            let target = if args.len() > 1 {
                let p = tv!(1)?.unwrap_or_default();
                match json_path_get(&root, &p) {
                    Some(v) => v.clone(),
                    None => return Ok(Some(Value::Null)),
                }
            } else {
                root
            };
            let len = match target {
                serde_json::Value::Array(a) => a.len(),
                serde_json::Value::Object(o) => o.len(),
                _ => 1,
            };
            Ok(Some(Value::Int(len as i64)))
        }
        "JSON_DEPTH" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let root: serde_json::Value = match serde_json::from_str(&v.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            fn depth(v: &serde_json::Value) -> i64 {
                match v {
                    serde_json::Value::Array(a) => {
                        if a.is_empty() { 1 } else { 1 + a.iter().map(depth).max().unwrap_or(0) }
                    }
                    serde_json::Value::Object(o) => {
                        if o.is_empty() { 1 } else { 1 + o.values().map(depth).max().unwrap_or(0) }
                    }
                    _ => 1,
                }
            }
            Ok(Some(Value::Int(depth(&root))))
        }
        "JSON_KEYS" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let root: serde_json::Value = match serde_json::from_str(&v.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            let target = if args.len() > 1 {
                let p = tv!(1)?.unwrap_or_default();
                match json_path_get(&root, &p) {
                    Some(v) => v.clone(),
                    None => return Ok(Some(Value::Null)),
                }
            } else {
                root
            };
            if let serde_json::Value::Object(o) = target {
                let keys: Vec<serde_json::Value> = o.keys().map(|k| serde_json::Value::String(k.clone())).collect();
                Ok(Some(Value::Str(serde_json::to_string(&keys).unwrap_or_default())))
            } else {
                Ok(Some(Value::Null))
            }
        }
        "JSON_OBJECT" => {
            if !args.len().is_multiple_of(2) {
                return Err(MysqlError::new(
                    1582,
                    "42000",
                    "Incorrect parameter count in the call to native function 'json_object'",
                ));
            }
            let mut map = serde_json::Map::new();
            let mut i = 0;
            while i + 1 < args.len() {
                let k = tv!(i)?.unwrap_or_default();
                let v = av!(i + 1)?;
                let jv = json_value_from_operand(&v);
                map.insert(k, jv);
                i += 2;
            }
            Ok(Some(Value::Str(serde_json::to_string(&serde_json::Value::Object(map)).unwrap_or_default())))
        }
        "JSON_ARRAY" => {
            let mut arr = Vec::new();
            for i in 0..args.len() {
                let v = av!(i)?;
                arr.push(json_value_from_operand(&v));
            }
            Ok(Some(Value::Str(serde_json::to_string(&serde_json::Value::Array(arr)).unwrap_or_default())))
        }
        "__CAST_UNSIGNED" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let n: i128 = if let Value::Decimal(d, 0) = &v {
                *d
            } else { match &v {
                Value::Int(i) => *i as i128,
                Value::Double(d) => *d as i128,
                Value::Decimal(d, s) => crate::types::decimal_f64(*d, *s).trunc() as i128,
                Value::Str(s) => {
                    let txt = numeric_text_of(&Value::Str(s.clone()));
                    txt.trim().parse::<i128>().or_else(|_| txt.trim().parse::<f64>().map(|f| f.trunc() as i128)).unwrap_or(0)
                }
                Value::Bytes(b) => {
                    let txt = numeric_text_of(&Value::Bytes(b.clone()));
                    txt.trim().parse::<i128>().or_else(|_| txt.trim().parse::<f64>().map(|f| f.trunc() as i128)).unwrap_or(0)
                }
                Value::Null => 0,
            } };
            let out = if n < 0 {
                n + (1i128 << 64)
            } else if n >= (1i128 << 64) {
                n % (1i128 << 64)
            } else {
                n
            };
            Ok(Some(Value::Decimal(out, 0)))
        }
        "__CAST_BINARY_LEN" => {
            let v = av!(0)?;
            let nraw = av!(1)?.as_i64().unwrap_or(-1);
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let mut bytes = match v {
                Value::Bytes(b) => b,
                Value::Str(s) => crate::types::encode_blob_string(&s),
                other => other.to_text().unwrap_or_default().into_bytes(),
            };
            if nraw < 0 {
                return Ok(Some(Value::Bytes(bytes)));
            }
            let n = nraw as usize;
            if n == 0 {
                bytes.clear();
            } else if bytes.len() > n {
                bytes.truncate(n);
            } else if bytes.len() < n {
                bytes.resize(n, 0);
            }
            Ok(Some(Value::Bytes(bytes)))
        }
        "__CAST_TIME_FSP" => {
            let v = av!(0)?;
            let fsp = av!(1)?.as_i64().unwrap_or(0).clamp(0, 6) as usize;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let base = cast_value(v, &DataType::Time);
            let Value::Str(s) = base else {
                return Ok(Some(Value::Null));
            };
            let neg = s.starts_with('-');
            let body = s.trim_start_matches('-');
            let (hms, frac) = match body.split_once('.') {
                Some((a, b)) => (a, b),
                None => (body, ""),
            };
            if fsp == 0 {
                // round fractional seconds at the seconds position
                let frac_us: i64 = {
                    let digs: String = frac.chars().take(6).collect();
                    format!("{:0<6}", digs).parse().unwrap_or(0)
                };
                if frac_us >= 500_000 {
                    let parts: Vec<&str> = hms.split(':').collect();
                    if parts.len() == 3 {
                        let h: i64 = parts[0].parse().unwrap_or(0);
                        let m: i64 = parts[1].parse().unwrap_or(0);
                        let s: i64 = parts[2].parse().unwrap_or(0);
                        let mut total = h * 3600 + m * 60 + s + 1;
                        let max = 838 * 3600 + 59 * 60 + 59;
                        if total > max {
                            total = max;
                        }
                        let nh = total / 3600;
                        let nm = (total % 3600) / 60;
                        let ns = total % 60;
                        return Ok(Some(Value::Str(format!(
                            "{}{:02}:{:02}:{:02}",
                            if neg { "-" } else { "" },
                            nh, nm, ns
                        ))));
                    }
                }
                return Ok(Some(Value::Str(format!("{}{}", if neg { "-" } else { "" }, hms))));
            }
            let padded = format!("{:0<6}", frac);
            let digits: Vec<u8> = padded.bytes().take(6).collect();
            let mut us: i64 = 0;
            for d in &digits {
                us = us * 10 + (*d - b'0') as i64;
            }
            let scale = 10i64.pow((6 - fsp) as u32);
            let rem = us % scale;
            let mut rounded_us = (us / scale) * scale;
            if rem * 2 >= scale {
                rounded_us += scale;
            }
            let parts: Vec<&str> = hms.split(':').collect();
            let mut h: i64 = parts.first().and_then(|x| x.parse().ok()).unwrap_or(0);
            let mut m: i64 = parts.get(1).and_then(|x| x.parse().ok()).unwrap_or(0);
            let mut s: i64 = parts.get(2).and_then(|x| x.parse().ok()).unwrap_or(0);
            if rounded_us >= 1_000_000 {
                rounded_us -= 1_000_000;
                s += 1;
                if s >= 60 {
                    s -= 60;
                    m += 1;
                    if m >= 60 {
                        m -= 60;
                        h += 1;
                    }
                }
            }
            let frac_out = format!("{:06}", rounded_us);
            let take = &frac_out[..fsp];
            let trimmed = take.trim_end_matches('0');
            Ok(Some(Value::Str(format!(
                "{}{:02}:{:02}:{:02}{}",
                if neg { "-" } else { "" },
                h,
                m,
                s,
                if trimmed.is_empty() { String::new() } else { format!(".{}", trimmed) }
            ))))
        }
        "__NULLSAFE_EQ" => {
            let l = args.first();
            let lrow = if let Some(e) = l {
                matches!(e, Expr::Row(_) | Expr::Subquery(_))
            } else { false };
            let rrow = args.get(1).map(|e| matches!(e, Expr::Row(_) | Expr::Subquery(_))).unwrap_or(false);
            if lrow || rrow {
                let le = match l {
                    Some(e) => e,
                    None => return Ok(Some(Value::Null)),
                };
                let re = match args.get(1) {
                    Some(e) => e,
                    None => return Ok(Some(Value::Null)),
                };
                let lv = eval_row_operand(access, session, le, cols, row)?;
                let rv = eval_row_operand(access, session, re, cols, row)?;
                return Ok(Some(Value::Int((lv == rv) as i64)));
            }
            let a = av!(0)?;
            let b = av!(1)?;
            Ok(Some(Value::Int((a == b) as i64)))
        }
        "__BINARY" => Ok(Some(av!(0)?)),
        "__INT_DIV" => {
            let a = av!(0)?;
            let b = av!(1)?;
            if a.is_null() || b.is_null() {
                return Ok(Some(Value::Null));
            }
            let x = a.as_f64().unwrap_or(0.0);
            let y = b.as_f64().unwrap_or(0.0);
            if y == 0.0 {
                return Ok(Some(Value::Null));
            }
            Ok(Some(Value::Int((x / y).trunc() as i64)))
        }
        "__XOR" => {
            let a = av!(0)?.truthy();
            let b = av!(1)?.truthy();
            Ok(Some(Value::Int((a ^ b) as i64)))
        }
        "__BIT_AND" | "__BIT_OR" | "__BIT_XOR" | "__SHL" | "__SHR" => {
            let a = numeric_round_i64(&av!(0)?) as u64;
            let b = numeric_round_i64(&av!(1)?) as u64;
            let out = match upper {
                "__BIT_AND" => a & b,
                "__BIT_OR" => a | b,
                "__BIT_XOR" => a ^ b,
                "__SHL" => a.wrapping_shl(b as u32),
                _ => a.wrapping_shr(b as u32),
            };
            Ok(Some(Value::Int(out as i64)))
        }
        "__BIT_NOT" => {
            let a = numeric_round_i64(&av!(0)?) as u64;
            Ok(Some(Value::Int((!a) as i64)))
        }
        "LIKE_ESCAPE" => {
            let lv = av!(0)?;
            let pv = av!(1)?;
            let ev = av!(2)?;
            let neg = av!(3)?.as_i64().unwrap_or(0) != 0;
            if lv.is_null() || pv.is_null() || ev.is_null() {
                return Ok(Some(Value::Null));
            }
            let text = lv.to_text().unwrap_or_default();
            let pat = pv.to_text().unwrap_or_default();
            let esc = ev.to_text().unwrap_or_default();
            if esc.chars().count() > 1 {
                return Err(MysqlError::new(
                    1210,
                    "HY000",
                    "Incorrect arguments to ESCAPE",
                ));
            }
            let esc = esc.chars().next();
            let m = like_match_escape(&text, &pat, esc);
            Ok(Some(Value::Int(if neg { !m } else { m } as i64)))
        }
        "UUID" => {
            use std::sync::atomic::{AtomicU64, Ordering as AOrd};
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let n = SEQ.fetch_add(1, AOrd::Relaxed);
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            let a = t as u32;
            let b = (t >> 32) as u16;
            let c = ((t >> 48) as u16 & 0x0fff) | 0x4000;
            let d = ((n as u16) & 0x3fff) | 0x8000;
            let e = n;
            Ok(Some(Value::Str(format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                a, b, c, d, e & 0xffff_ffff_ffff
            ))))
        }
        "CHARSET" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            Ok(Some(Value::Str(if matches!(v, Value::Bytes(_)) { "binary" } else { "utf8mb4" }.to_string())))
        }
        "COLLATION" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            Ok(Some(Value::Str(if matches!(v, Value::Bytes(_)) { "binary" } else { "utf8mb4_0900_bin" }.to_string())))
        }
        "COERCIBILITY" => Ok(Some(Value::Int(4))),
        "CONNECTION_ID" => Ok(Some(Value::Int(session.conn_id as i64))),
        "EXTRACT" => {
            let unit = match args.first() {
                Some(Expr::Lit(Value::Str(u))) => u.to_ascii_uppercase(),
                _ => tv!(0)?.unwrap_or_default().to_ascii_uppercase(),
            };
            let v = av!(1)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                if unit == "WEEK" {
                    return Ok(Some(Value::Int(1)));
                }
                return Ok(Some(Value::Int(0)));
            };
            let val = match unit.as_str() {
                "YEAR" => p.0,
                "QUARTER" => (p.1 as i64 - 1) / 3 + 1,
                "MONTH" => p.1 as i64,
                "WEEK" => ((days_from_civil(p.0, p.1, p.2) - days_from_civil(p.0, 1, 1)) / 7) + 1,
                "DAY" => p.2 as i64,
                "HOUR" => p.3 as i64,
                "MINUTE" => p.4 as i64,
                "SECOND" => p.5 as i64,
                "MICROSECOND" => 0,
                "YEAR_MONTH" => p.0 * 100 + p.1 as i64,
                "DAY_HOUR" => (p.2 as i64) * 100 + p.3 as i64,
                "DAY_MINUTE" => ((p.2 as i64) * 10000) + (p.3 as i64) * 100 + p.4 as i64,
                "DAY_SECOND" => (p.2 as i64) * 1_000_000 + (p.3 as i64) * 10000 + (p.4 as i64) * 100 + p.5 as i64,
                "HOUR_MINUTE" => (p.3 as i64) * 100 + p.4 as i64,
                "HOUR_SECOND" => (p.3 as i64) * 10000 + (p.4 as i64) * 100 + p.5 as i64,
                "MINUTE_SECOND" => (p.4 as i64) * 100 + p.5 as i64,
                _ => 0,
            };
            Ok(Some(Value::Int(val)))
        }
        "QUARTER" | "DAYOFYEAR" | "DAYOFWEEK" | "WEEKDAY" | "DAYNAME" | "MONTHNAME" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let p = match date_parts_of(&v) {
                Some(p) => p,
                None => {
                    if matches!(upper, "DAYNAME" | "MONTHNAME") {
                        return Ok(Some(Value::Null));
                    }
                    if let Some(t) = v.to_text() {
                        if t.starts_with("0000-00-00")
                            || t == "0"
                            || t.eq_ignore_ascii_case("false")
                        {
                            return Ok(Some(Value::Int(0)));
                        }
                    }
                    return Ok(Some(Value::Null));
                }
            };
            let out = match upper {
                "QUARTER" => Value::Int(((p.1 as i64 - 1) / 3) + 1),
                "DAYOFYEAR" => Value::Int(days_from_civil(p.0, p.1, p.2) - days_from_civil(p.0, 1, 1) + 1),
                "DAYOFWEEK" => Value::Int((days_from_civil(p.0, p.1, p.2) + 4).rem_euclid(7) + 1),
                "WEEKDAY" => Value::Int(weekday_index(p.0, p.1, p.2)),
                "DAYNAME" => {
                    const N: [&str; 7] = ["Monday","Tuesday","Wednesday","Thursday","Friday","Saturday","Sunday"];
                    Value::Str(N[weekday_index(p.0, p.1, p.2) as usize].to_string())
                }
                _ => {
                    const N: [&str; 12] = ["January","February","March","April","May","June","July","August","September","October","November","December"];
                    Value::Str(N[(p.1 as usize).clamp(1, 12) - 1].to_string())
                }
            };
            Ok(Some(out))
        }
        "YEARWEEK" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            if p.0 == 0 {
                return Ok(Some(Value::Int(0)));
            }
            let mode = if args.len() > 1 {
                av!(1)?.as_i64().unwrap_or(0)
            } else {
                0
            };
            let monday_first = matches!(mode, 1 | 3 | 5 | 7);
            let jan1 = days_from_civil(p.0, 1, 1);
            let doy = days_from_civil(p.0, p.1, p.2) - jan1;
            let wd_jan1 = if monday_first {
                weekday_index(p.0, 1, 1)
            } else {
                (days_from_civil(p.0, 1, 1) + 4).rem_euclid(7)
            };
            let week = (doy + 7 - ((doy + wd_jan1).rem_euclid(7))).div_euclid(7);
            let week = if week == 0 { 1 } else { week };
            Ok(Some(Value::Int(p.0 * 100 + week)))
        }
        "MAKEDATE" => {
            let (y, d) = match (av!(0)?, av!(1)?) {
                (Value::Null, _) | (_, Value::Null) => return Ok(Some(Value::Null)),
                (a, b) => (a.as_i64().unwrap_or(0), b.as_i64().unwrap_or(0)),
            };
            if d <= 0 {
                return Ok(Some(Value::Null));
            }
            let (yy, mm, dd) = civil_from_days(days_from_civil(y, 1, 1) + d - 1);
            Ok(Some(Value::Str(format!("{:04}-{:02}-{:02}", yy, mm, dd))))
        }
        "MAKETIME" => {
            let (h, m, s) = (av!(0)?, av!(1)?, av!(2)?);
            if h.is_null() || m.is_null() || s.is_null() {
                return Ok(Some(Value::Null));
            }
            let hf = h.as_f64().unwrap_or(0.0);
            let mf = m.as_f64().unwrap_or(0.0);
            let sf = s.as_f64().unwrap_or(0.0);
            if !hf.is_finite() || !mf.is_finite() || !sf.is_finite() {
                return Ok(Some(Value::Null));
            }
            if sf < 0.0 || sf >= 60.0 || mf < 0.0 || mf >= 60.0 {
                return Ok(Some(Value::Null));
            }
            let mut total_us = ((hf.abs() * 3600.0 + mf * 60.0 + sf) * 1_000_000.0).round() as i64;
            let max_us: i64 = (838 * 3600 + 59 * 60 + 59) * 1_000_000;
            if total_us > max_us {
                total_us = max_us;
            }
            let neg = hf < 0.0 || (hf == 0.0 && sf < 0.0);
            let secs = total_us / 1_000_000;
            let frac = total_us % 1_000_000;
            let hh = secs / 3600;
            let mm = (secs % 3600) / 60;
            let ss = secs % 60;
            let mut out = format!("{}{:02}:{:02}:{:02}", if neg { "-" } else { "" }, hh, mm, ss);
            if frac != 0 {
                let f = format!("{:06}", frac);
                out.push('.');
                out.push_str(f.trim_end_matches('0'));
            }
            Ok(Some(Value::Str(out)))
        }
        "LAST_DAY" => {
            let v = av!(0)?;
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            Ok(Some(Value::Str(format!("{:04}-{:02}-{:02}", p.0, p.1, days_in_month(p.0, p.1)))))
        }
        "SEC_TO_TIME" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let total = v.as_f64().unwrap_or(0.0);
            if !total.is_finite() {
                return Ok(Some(Value::Null));
            }
            let neg = total < 0.0;
            let max_secs = 838 * 3600 + 59 * 60 + 59;
            let abs = total.abs().min(max_secs as f64);
            let us = (abs * 1_000_000.0).round() as i64;
            let secs = us / 1_000_000;
            let frac = us % 1_000_000;
            let hh = secs / 3600;
            let mm = (secs % 3600) / 60;
            let ss = secs % 60;
            let mut out = format!("{}{:02}:{:02}:{:02}", if neg { "-" } else { "" }, hh, mm, ss);
            if frac != 0 {
                let f = format!("{:06}", frac);
                out.push('.');
                out.push_str(f.trim_end_matches('0'));
            }
            Ok(Some(Value::Str(out)))
        }
        "TIMESTAMPDIFF" => {
            let unit = match args.first() {
                Some(Expr::Lit(Value::Str(u))) => u.to_ascii_uppercase(),
                Some(Expr::Col(c)) => c.to_ascii_uppercase(),
                _ => tv!(0)?.unwrap_or_default().to_ascii_uppercase(),
            };
            let a = av!(1)?;
            let b = av!(2)?;
            if a.is_null() || b.is_null() {
                return Ok(Some(Value::Null));
            }
            let (Some(pa), Some(pb)) = (date_parts_of(&a), date_parts_of(&b)) else {
                return Ok(Some(Value::Null));
            };
            let frac_us = |v: &Value| -> i64 {
                let Some(t) = v.to_text() else { return 0 };
                if !t.contains(':') {
                    return 0;
                }
                match t.rsplit_once('.') {
                    Some((_, f)) => {
                        let digs: String = f.chars().take(6).collect();
                        let padded = format!("{:0<6}", digs);
                        padded.parse::<i64>().unwrap_or(0)
                    }
                    None => 0,
                }
            };
            let sign_of = |v: &Value| -> i64 {
                if v.to_text().map(|t| t.trim_start().starts_with('-')).unwrap_or(false) {
                    -1
                } else {
                    1
                }
            };
            let us_a = days_from_civil(pa.0, pa.1, pa.2) * 86_400_000_000
                + (pa.3 as i64) * 3_600_000_000
                + (pa.4 as i64) * 60_000_000
                + (pa.5 as i64) * 1_000_000
                + sign_of(&a) * frac_us(&a);
            let us_b = days_from_civil(pb.0, pb.1, pb.2) * 86_400_000_000
                + (pb.3 as i64) * 3_600_000_000
                + (pb.4 as i64) * 60_000_000
                + (pb.5 as i64) * 1_000_000
                + sign_of(&b) * frac_us(&b);
            let diff = us_b - us_a;
            let val = match unit.as_str() {
                "MICROSECOND" => diff,
                "SECOND" => diff / 1_000_000,
                "MINUTE" => diff / 60_000_000,
                "HOUR" => diff / 3_600_000_000,
                "DAY" => diff / 86_400_000_000,
                "WEEK" => diff / (7 * 86_400_000_000),
                "MONTH" => {
                    let mut m = (pb.0 - pa.0) * 12 + pb.1 as i64 - pa.1 as i64;
                    let a_rem = (pa.2 as i64, pa.3, pa.4, pa.5);
                    let b_rem = (pb.2 as i64, pb.3, pb.4, pb.5);
                    if diff >= 0 && b_rem < a_rem {
                        m -= 1;
                    } else if diff < 0 && b_rem > a_rem {
                        m += 1;
                    }
                    m
                }
                "QUARTER" => {
                    let mut m = (pb.0 - pa.0) * 12 + pb.1 as i64 - pa.1 as i64;
                    let a_rem = (pa.2 as i64, pa.3, pa.4, pa.5);
                    let b_rem = (pb.2 as i64, pb.3, pb.4, pb.5);
                    if diff >= 0 && b_rem < a_rem {
                        m -= 1;
                    } else if diff < 0 && b_rem > a_rem {
                        m += 1;
                    }
                    m / 3
                }
                "YEAR" => {
                    let mut y = pb.0 - pa.0;
                    let a_rem = (pa.1, pa.2, pa.3, pa.4, pa.5);
                    let b_rem = (pb.1, pb.2, pb.3, pb.4, pb.5);
                    if diff >= 0 && b_rem < a_rem {
                        y -= 1;
                    } else if diff < 0 && b_rem > a_rem {
                        y += 1;
                    }
                    y
                }
                _ => return Ok(Some(Value::Null)),
            };
            let _ = us_a;
            Ok(Some(Value::Int(val)))
        }
        "TIME_TO_SEC" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            let neg = v.to_text().map(|s| s.trim_start().starts_with('-')).unwrap_or(false);
            let secs = (p.3 as i64) * 3600 + (p.4 as i64) * 60 + p.5 as i64;
            Ok(Some(Value::Int(if neg { -secs } else { secs })))
        }
        "TIME_FORMAT" | "DATE_FORMAT" => {
            let (v, f) = match (av!(0)?, tv!(1)?) {
                (v, Some(f)) if !v.is_null() => (v, f),
                _ => return Ok(Some(Value::Null)),
            };
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            Ok(Some(Value::Str(format_datetime(p, &f))))
        }
        "DATETIME" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            Ok(Some(Value::Str(format_parts(p))))
        }
        "TIMESTAMPADD" => {
            let unit = match args.first() {
                Some(Expr::Lit(Value::Str(u))) => u.to_ascii_uppercase(),
                _ => tv!(0)?.unwrap_or_default().to_ascii_uppercase(),
            };
            let n = av!(1)?.as_i64().unwrap_or(0);
            let v = av!(2)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            Ok(Some(Value::Str(add_interval(p, n, &unit))))
        }
        "TIMESTAMP" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            let mut p = p;
            if args.len() > 1 {
                if let Some(tp) = date_parts_of(&av!(1)?) {
                    let total = (p.3 as i64) * 3600 + (p.4 as i64) * 60 + p.5 as i64
                        + (tp.3 as i64) * 3600 + (tp.4 as i64) * 60 + tp.5 as i64;
                    let day_add = total / 86400;
                    let rem = total.rem_euclid(86400);
                    let (y, m, d) = civil_from_days(days_from_civil(p.0, p.1, p.2) + day_add);
                    p = (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32);
                }
            }
            Ok(Some(Value::Str(format_parts(p))))
        }
        "ADDDATE" | "SUBDATE" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            let sign: i64 = if upper == "SUBDATE" { -1 } else { 1 };
            if let Some(Expr::Func(f, inner)) = args.get(1) {
                if f.eq_ignore_ascii_case("INTERVAL") {
                    let n = arg_value(access, inner, 0, cols, row, session)?.as_i64().unwrap_or(0);
                    let unit = arg_value(access, inner, 1, cols, row, session)?.to_text().unwrap_or_default().to_uppercase();
                    let shifted = add_interval(p, sign * n, &unit);
                    return Ok(Some(Value::Str(shifted)));
                }
            }
            let days = av!(1)?.as_i64().unwrap_or(0) * sign;
            let (y, m, d) = civil_from_days(days_from_civil(p.0, p.1, p.2) + days);
            Ok(Some(Value::Str(format!("{:04}-{:02}-{:02}", y, m, d))))
        }
        _ => Ok(None),
    }
}

fn like_match_escape(text: &str, pattern: &str, escape: Option<char>) -> bool {
    #[derive(Clone)]
    enum T { Lit(char), Any, One }
    let mut toks: Vec<T> = Vec::new();
    let mut it = pattern.chars();
    while let Some(c) = it.next() {
        if Some(c) == escape {
            match it.next() {
                Some(n) => toks.push(T::Lit(n)),
                None => toks.push(T::Lit(c)),
            }
        } else if c == '%' {
            toks.push(T::Any);
        } else if c == '_' {
            toks.push(T::One);
        } else {
            toks.push(T::Lit(c));
        }
    }
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![false; toks.len() + 1];
    dp[0] = true;
    for j in 1..=toks.len() {
        if matches!(toks[j - 1], T::Any) {
            dp[j] = dp[j - 1];
        }
    }
    for i in 1..=t.len() {
        let mut next = vec![false; toks.len() + 1];
        for j in 1..=toks.len() {
            next[j] = match toks[j - 1] {
                T::Any => next[j - 1] || dp[j],
                T::One => dp[j - 1],
                T::Lit(c) => dp[j - 1] && c == t[i - 1],
            };
        }
        dp = next;
    }
    dp[toks.len()]
}

fn json_value_from_operand(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Int(i) => serde_json::Value::Number((*i).into()),
        Value::Double(d) => serde_json::Number::from_f64(*d)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Decimal(d, s) => serde_json::Number::from_f64(crate::types::decimal_f64(*d, *s))
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Str(s) => serde_json::from_str::<serde_json::Value>(s)
            .unwrap_or_else(|_| serde_json::Value::String(s.clone())),
        Value::Bytes(b) => serde_json::Value::String(String::from_utf8_lossy(b).into_owned()),
    }
}

fn json_path_get<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let p = path.trim();
    if p == "$" {
        return Some(root);
    }
    let mut rest = p.strip_prefix('$')?;
    let mut cur = root;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('.') {
            let end = after
                .find(['.', '['])
                .unwrap_or(after.len());
            let mut key = &after[..end];
            if key.starts_with('"') && key.ends_with('"') && key.len() >= 2 {
                key = &key[1..key.len() - 1];
            }
            cur = match cur {
                serde_json::Value::Object(o) => o.get(key)?,
                _ => return None,
            };
            rest = &after[end..];
        } else {
            let after = rest.strip_prefix('[')?;
            let end = after.find(']')?;
            let idx_s = after[..end].trim().trim_matches('"').trim_matches('\'');
            let idx: usize = idx_s.parse().ok()?;
            cur = match cur {
                serde_json::Value::Array(a) => a.get(idx)?,
                serde_json::Value::Object(o) => {
                    let key = idx_s.to_string();
                    o.get(&key)?
                }
                _ => return None,
            };
            rest = &after[end + 1..];
        }
    }
    Some(cur)
}

fn json_contains(container: &serde_json::Value, cand: &serde_json::Value) -> bool {
    match (container, cand) {
        (serde_json::Value::Array(a), serde_json::Value::Array(c)) => {
            c.iter().all(|cv| a.iter().any(|av| json_contains(av, cv) || av == cv))
        }
        (serde_json::Value::Array(a), _) => a.iter().any(|av| av == cand),
        (serde_json::Value::Object(o), serde_json::Value::Object(c)) => c.iter().all(|(k, cv)| {
            o.get(k).map(|ov| json_contains(ov, cv) || ov == cv).unwrap_or(false)
        }),
        _ => container == cand,
    }
}

fn json_overlaps(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    match (a, b) {
        (serde_json::Value::Array(aa), serde_json::Value::Array(bb)) => {
            aa.iter().any(|x| bb.iter().any(|y| x == y))
        }
        (serde_json::Value::Object(ao), serde_json::Value::Object(bo)) => ao
            .iter()
            .any(|(k, v)| bo.get(k).map(|bv| bv == v).unwrap_or(false)),
        _ => a == b,
    }
}

fn date_parts_of(v: &Value) -> Option<(i64, u32, u32, u32, u32, u32)> {
    let text = v.to_text()?;
    crate::types::parse_datetime_parts(&text)
}

fn numeric_round_i64(v: &Value) -> i64 {
    match v {
        Value::Null => 0,
        Value::Int(i) => *i,
        Value::Double(d) => d.round() as i64,
        Value::Decimal(d, s) => (*d as f64 / 10f64.powi(*s as i32)).round() as i64,
        Value::Str(s) => s.trim().parse::<f64>().map(|f| f.round() as i64).unwrap_or(0),
        Value::Bytes(b) => String::from_utf8_lossy(b).trim().parse::<f64>().map(|f| f.round() as i64).unwrap_or(0),
    }
}

fn helpers_b64_encode(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(b[2] & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn helpers_b64_val(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn helpers_b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::new();
    for b in s.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        vals.push(helpers_b64_val(b)?);
    }
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        out.push((chunk[0] << 2) | (chunk[1] >> 4));
        if chunk.len() > 2 {
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
        }
        if chunk.len() > 3 {
            out.push((chunk[2] << 6) | chunk[3]);
        }
    }
    Some(out)
}

fn helpers_str_to_date(input: &str, fmt: &str) -> Option<(bool, bool, String)> {
    // Returns (has_date, has_time, normalized). Supports the common MySQL
    // STR_TO_DATE format specifiers used by upstream compatibility tests.
    let ib: Vec<char> = input.trim().chars().collect();
    let fb: Vec<char> = fmt.chars().collect();
    let mut ii = 0usize;
    let mut fi = 0usize;
    let (mut y, mut mo, mut d, mut h, mut mi, mut s) = (1970i64, 1u32, 1u32, 0u32, 0u32, 0u32);
    let mut has_date = false;
    let mut has_time = false;
    let mut pm: Option<bool> = None;
    fn take_digits(ib: &[char], ii: &mut usize, min: usize, max: usize) -> Option<u32> {
        let start = *ii;
        let mut n = 0usize;
        let mut v = 0u32;
        while *ii < ib.len() && n < max && ib[*ii].is_ascii_digit() {
            v = v * 10 + (ib[*ii] as u32 - '0' as u32);
            *ii += 1;
            n += 1;
        }
        if n < min {
            *ii = start;
            None
        } else {
            Some(v)
        }
    }
    while fi < fb.len() {
        let c = fb[fi];
        if c == '%' {
            fi += 1;
            if fi >= fb.len() {
                return None;
            }
            let spec = fb[fi];
            fi += 1;
            match spec {
                'Y' => { y = take_digits(&ib, &mut ii, 1, 4)? as i64; has_date = true; }
                'y' => {
                    let v = take_digits(&ib, &mut ii, 1, 2)?;
                    y = if v < 70 { 2000 + v as i64 } else { 1900 + v as i64 };
                    has_date = true;
                }
                'm' | 'c' => {
                    mo = take_digits(&ib, &mut ii, 1, 2)?;
                    if !(1..=12).contains(&mo) { return None; }
                    has_date = true;
                }
                'd' | 'e' => {
                    d = take_digits(&ib, &mut ii, 1, 2)?;
                    if !(1..=31).contains(&d) { return None; }
                    has_date = true;
                }
                'H' | 'k' | 'h' | 'I' => { h = take_digits(&ib, &mut ii, 1, 2)?; has_time = true; }
                'i' => { mi = take_digits(&ib, &mut ii, 1, 2)?; has_time = true; }
                's' | 'S' => { s = take_digits(&ib, &mut ii, 1, 2)?; has_time = true; }
                'p' => {
                    if ii + 1 >= ib.len() { return None; }
                    let a = ib[ii].to_ascii_uppercase();
                    let b = ib[ii + 1].to_ascii_uppercase();
                    pm = match (a, b) { ('A', 'M') => Some(false), ('P', 'M') => Some(true), _ => return None };
                    ii += 2;
                    has_time = true;
                }
                'T' => {
                    h = take_digits(&ib, &mut ii, 1, 2)?;
                    if ii < ib.len() && ib[ii] == ':' { ii += 1; }
                    mi = take_digits(&ib, &mut ii, 1, 2)?;
                    if ii < ib.len() && ib[ii] == ':' { ii += 1; }
                    s = take_digits(&ib, &mut ii, 1, 2)?;
                    has_time = true;
                }
                '%' => {
                    if ii >= ib.len() || ib[ii] != '%' { return None; }
                    ii += 1;
                }
                _ => {
                    // Skip unsupported literal spec: consume one matching char.
                    if ii < ib.len() { ii += 1; }
                }
            }
        } else if c.is_whitespace() {
            while ii < ib.len() && ib[ii].is_whitespace() { ii += 1; }
            fi += 1;
        } else {
            if ii >= ib.len() || ib[ii] != c { return None; }
            ii += 1;
            fi += 1;
        }
    }
    if ii != ib.len() {
        return None;
    }
    if let Some(p) = pm {
        if h == 12 { h = 0; }
        if p { h += 12; }
    }
    let out = if has_date && has_time {
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, mo, d, h, mi, s)
    } else if has_date {
        format!("{:04}-{:02}-{:02}", y, mo, d)
    } else if has_time {
        format!("{:02}:{:02}:{:02}", h, mi, s)
    } else {
        return None;
    };
    Some((has_date, has_time, out))
}

/// (Y, M, D, h, m, s)
pub(crate) fn parse_datetime(s: &str) -> Option<(i64, u32, u32, u32, u32, u32)> {
    crate::types::parse_datetime_parts(s)
}

pub(crate) fn days_of(p: (i64, u32, u32, u32, u32, u32)) -> i64 {
    days_from_civil(p.0, p.1, p.2)
}

pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub(crate) fn format_parts(p: (i64, u32, u32, u32, u32, u32)) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        p.0, p.1, p.2, p.3, p.4, p.5
    )
}

pub(crate) fn add_interval(p: (i64, u32, u32, u32, u32, u32), amount: i64, unit: &str) -> String {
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

pub(crate) fn days_in_month(y: i64, m: u32) -> u32 {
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

pub(crate) fn format_datetime(p: (i64, u32, u32, u32, u32, u32), fmt: &str) -> String {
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
            Some('h') | Some('I') => {
                let h = p.3 % 12;
                out.push_str(&format!("{:02}", if h == 0 { 12 } else { h }));
            }
            Some('p') => out.push_str(if p.3 < 12 { "AM" } else { "PM" }),
            Some('r') => {
                let h = p.3 % 12;
                out.push_str(&format!(
                    "{:02}:{:02}:{:02} {}",
                    if h == 0 { 12 } else { h },
                    p.4,
                    p.5,
                    if p.3 < 12 { "AM" } else { "PM" }
                ));
            }
            Some('D') => {
                let suf = match p.2 % 100 {
                    11..=13 => "th",
                    _ => match p.2 % 10 {
                        1 => "st",
                        2 => "nd",
                        3 => "rd",
                        _ => "th",
                    },
                };
                out.push_str(&format!("{}{}", p.2, suf));
            }
            Some('j') => {
                let doy = days_from_civil(p.0, p.1, p.2) - days_from_civil(p.0, 1, 1) + 1;
                out.push_str(&format!("{:03}", doy));
            }
            Some('f') => out.push_str("000000"),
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

pub(crate) fn now_date_string() -> String {
    now_string().chars().take(10).collect()
}

pub(crate) fn now_time_string() -> String {
    now_string().chars().skip(11).collect()
}

pub(crate) fn arg_value(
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

fn parse_enum_labels(tn: &str) -> Vec<String> {
    let Some(start) = tn.find('(') else { return Vec::new(); };
    let Some(end) = tn.rfind(')') else { return Vec::new(); };
    if end <= start + 1 { return Vec::new(); }
    let inner = &tn[start + 1..end];
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if in_quote && chars.peek() == Some(&'\'') {
                cur.push('\'');
                chars.next();
            } else {
                in_quote = !in_quote;
            }
        } else if ch == ',' && !in_quote {
            out.push(cur.trim().trim_matches('\'').to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() || in_quote {
        out.push(cur.trim().trim_matches('\'').to_string());
    }
    out
}

fn enum_set_coerce(v: Value, col: &Column, is_set: bool) -> Option<SqlResult<Value>> {
    let tn = col.type_name.to_ascii_lowercase();
    if !(tn.starts_with("enum(") || tn.starts_with("set(")) {
        return None;
    }
    let labels = parse_enum_labels(&col.type_name);
    if labels.is_empty() {
        return None;
    }
    if is_set {
        let idxs: Vec<usize> = match &v {
            Value::Int(i) => {
                let bits = *i;
                if bits < 0 {
                    return Some(Err(MysqlError::new(1265, "HY000", format!("Data truncated for column '{}' at row 1", col.name))));
                }
                (0..labels.len()).filter(|b| (bits >> b) & 1 == 1).collect()
            }
            Value::Bytes(b) => {
                let text = String::from_utf8_lossy(b).into_owned();
                if text.is_empty() { Vec::new() } else { parse_enum_labels(&format!("({})", text)).iter().filter_map(|t| labels.iter().position(|l| l.eq_ignore_ascii_case(t))).collect() }
            }
            Value::Str(s) => {
                if s.is_empty() { Vec::new() } else { parse_enum_labels(&format!("({})", s)).iter().filter_map(|t| labels.iter().position(|l| l.eq_ignore_ascii_case(t))).collect() }
            }
            Value::Null => return Some(Ok(Value::Null)),
            _ => return Some(Err(MysqlError::new(1265, "HY000", format!("Data truncated for column '{}' at row 1", col.name)))),
        };
        if idxs.is_empty() {
            return Some(Ok(Value::Str(String::new())));
        }
        return Some(Ok(Value::Str(idxs.iter().map(|i| labels[*i].clone()).collect::<Vec<_>>().join(","))));
    }
    let chosen = match &v {
        Value::Int(i) => {
            if *i == 0 {
                return Some(Ok(Value::Str(String::new())));
            }
            if *i > 0 && (*i as usize) <= labels.len() {
                Some(labels[*i as usize - 1].clone())
            } else {
                return Some(Err(MysqlError::new(1265, "HY000", format!("Data truncated for column '{}' at row 1", col.name))));
            }
        }
        Value::Double(d) => {
            let i = *d as i64;
            if i == 0 {
                return Some(Ok(Value::Str(String::new())));
            }
            if i > 0 && (i as usize) <= labels.len() {
                Some(labels[i as usize - 1].clone())
            } else {
                return Some(Err(MysqlError::new(1265, "HY000", format!("Data truncated for column '{}' at row 1", col.name))));
            }
        }
        Value::Str(s) => {
            if s.is_empty() { Some(String::new()) } else {
                labels.iter().find(|l| l.eq_ignore_ascii_case(s.trim())).cloned().or_else(|| {
                    s.parse::<i64>().ok().and_then(|i| if i > 0 && (i as usize) <= labels.len() { Some(labels[i as usize - 1].clone()) } else if i == 0 { Some(String::new()) } else { None })
                })
            }
        }
        Value::Bytes(b) => {
            let s = String::from_utf8_lossy(b);
            if s.is_empty() { Some(String::new()) } else {
                labels.iter().find(|l| l.eq_ignore_ascii_case(s.trim())).cloned()
            }
        }
        Value::Null => return Some(Ok(Value::Null)),
        _ => None,
    };
    match chosen {
        Some(x) => Some(Ok(Value::Str(x))),
        None => Some(Err(MysqlError::new(1265, "HY000", format!("Data truncated for column '{}' at row 1", col.name)))),
    }
}

pub(crate) fn coerce_value(v: Value, col: &Column) -> SqlResult<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let tn_low = col.type_name.to_ascii_lowercase();
    let is_set = tn_low.starts_with("set(");
    if let Some(res) = enum_set_coerce(v.clone(), col, is_set) {
        return res;
    }
    if tn_low == "year" || tn_low.starts_with("year(") {
        let n = match &v {
            Value::Int(i) => Some(*i),
            Value::Double(d) => Some(*d as i64),
            Value::Decimal(d, sc) => Some(crate::types::decimal_f64(*d, *sc) as i64),
            Value::Str(s) => s.trim().parse::<i64>().ok(),
            Value::Bytes(b) => String::from_utf8_lossy(b).trim().parse::<i64>().ok(),
            Value::Null => None,
        };
        let y = match n {
            Some(0) => "0".to_string(),
            Some(1..=69) => format!("{}", 2000 + n.unwrap()),
            Some(70..=99) => format!("{}", 1900 + n.unwrap()),
            Some(i) if (1901..=2155).contains(&i) => i.to_string(),
            _ => "0".to_string(),
        };
        return Ok(Value::Str(y));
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
            let trimmed = s.trim_end_matches(' ');
            Value::Str(truncate_chars(trimmed, n as usize))
        }
        DataType::Text => Value::Str(v.to_text().unwrap_or_default()),
        DataType::Blob => {
            let mut bytes = match v {
                Value::Bytes(b) => b,
                Value::Str(s) => crate::types::encode_blob_string(&s),
                other => other.to_text().unwrap_or_default().into_bytes(),
            };
            if let Some(rest) = tn_low.strip_prefix("binary(") {
                if let Some(end) = rest.find(')') {
                    if let Ok(n) = rest[..end].trim().parse::<usize>() {
                        bytes.truncate(n);
                        if bytes.len() < n {
                            bytes.resize(n, 0);
                        }
                    }
                }
            }
            Value::Bytes(bytes)
        }
    })
}

pub(crate) fn truncate_chars(s: &str, n: usize) -> String {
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
        Expr::Bin(l, op, _r) => match op {
            BinOp::Add | BinOp::Sub => {
                if matches!(&**l, Expr::Func(n, _) if n.eq_ignore_ascii_case("INTERVAL"))
                    || matches!(infer_type(l, cols), DataType::Date | DataType::DateTime | DataType::Time)
                {
                    DataType::VarChar(255)
                } else {
                    DataType::Double
                }
            }
            BinOp::Mul | BinOp::Div | BinOp::Mod => DataType::Double,
            _ => DataType::BigInt,
        },
        Expr::Neg(_) => DataType::Double,
        Expr::Not(_) | Expr::IsNull(..) | Expr::Like(..) | Expr::In(..) | Expr::Between(..) => {
            DataType::BigInt
        }
        Expr::Func(n, _) if n.eq_ignore_ascii_case("LIKE_ESCAPE") => DataType::BigInt,
        Expr::Func(name, args) => {
            let mut upper = name.to_ascii_uppercase();
            if let Some(rest) = upper.strip_prefix("@@SESSION.") {
                upper = format!("@@{}", rest);
            } else if let Some(rest) = upper.strip_prefix("@@GLOBAL.") {
                upper = format!("@@{}", rest);
            } else if let Some(rest) = upper.strip_prefix("@@LOCAL.") {
                upper = format!("@@{}", rest);
            }
            match upper.as_str() {
                "COUNT" | "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "NTILE" => return DataType::BigInt,
                "LENGTH" | "OCTET_LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "ASCII"
                | "ORD" | "YEAR" | "MONTH" | "DAY" | "DAYOFMONTH" | "HOUR" | "MINUTE"
                | "SECOND" | "DATEDIFF" | "SLEEP" | "SIGN" | "LOCATE" | "INSTR"
                | "UNIX_TIMESTAMP" | "LAST_INSERT_ID" | "EXTRACT" | "QUARTER" | "DAYOFYEAR"
                | "DAYOFWEEK" | "WEEKDAY" | "YEARWEEK" | "TIME_TO_SEC" | "INET_ATON"
                | "IS_IPV4" | "IS_IPV6" | "IS_IPV4_COMPAT" | "IS_IPV4_MAPPED"
                | "BIT_LENGTH" | "FIND_IN_SET" | "STRCMP" | "COERCIBILITY"
                | "TIMESTAMPDIFF" | "BIT_AND" | "BIT_OR" | "BIT_XOR"
                | "__NULLSAFE_EQ" | "__XOR" | "__BIT_AND" | "__BIT_OR" | "__BIT_XOR"
                | "__SHL" | "__SHR" | "__BIT_NOT" | "__INT_DIV" => {
                    return DataType::BigInt
                }
                "STD" | "STDDEV" | "STDDEV_POP" | "STDDEV_SAMP" | "VARIANCE" | "VAR_POP"
                | "VAR_SAMP" | "PERCENT_RANK" | "CUME_DIST" => return DataType::Double,
                "POW" | "POWER" | "SQRT" | "PI" | "SIN" | "COS" | "TAN" | "ASIN" | "ACOS" | "ATAN" | "COT"
                | "DEGREES" | "RADIANS" | "EXP" | "LN" | "LOG" | "LOG2" | "LOG10" => {
                    return DataType::Double
                }
                "INET6_ATON" => return DataType::Blob,
                "CEIL" | "CEILING" | "FLOOR" => {
                    return match args.first().map(|a| infer_type(a, cols)) {
                        Some(DataType::Int) | Some(DataType::BigInt) => DataType::BigInt,
                        _ => DataType::BigInt,
                    }
                }
                "ROUND" => return DataType::Double,
                "ABS" => {
                    return args.first().map(|a| infer_type(a, cols)).unwrap_or(DataType::Double)
                }
                "TRUNCATE" => {
                    return match args.first() {
                        Some(Expr::Lit(Value::Int(_))) => DataType::BigInt,
                        Some(Expr::Lit(Value::Str(_))) => DataType::Double,
                        Some(Expr::Lit(Value::Double(_))) => DataType::Double,
                        Some(Expr::Lit(Value::Decimal(d, sc))) => {
                            if crate::types::decimal_f64(*d, *sc).abs() >= 1e100 {
                                DataType::Double
                            } else {
                                DataType::VarChar(255)
                            }
                        }
                        _ => DataType::VarChar(255),
                    }
                }
                "AVG" => return DataType::Double,
                "SUM" => {
                    return match args.first().map(|a| infer_type(a, cols)) {
                        Some(DataType::Int) | Some(DataType::BigInt) => DataType::BigInt,
                        Some(DataType::Decimal { scale, .. }) => DataType::Decimal { precision: 65, scale },
                        _ => DataType::Double,
                    }
                }
                "MIN" | "MAX" | "ANY_VALUE" => {
                    return args
                        .first()
                        .map(|a| infer_type(a, cols))
                        .unwrap_or(DataType::VarChar(255))
                }
                "LEAD" | "LAG" | "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" => {
                    return args.first().map(|a| infer_type(a, cols)).unwrap_or(DataType::VarChar(255))
                }
                "IF" => {
                    return args.get(1).map(|a| infer_type(a, cols)).unwrap_or(DataType::VarChar(255))
                }
                "GREATEST" | "LEAST" => {
                    let tys: Vec<DataType> = args.iter().map(|a| infer_type(a, cols)).collect();
                    if tys.iter().any(|t| matches!(t, DataType::VarChar(_) | DataType::Text)) {
                        return DataType::VarChar(255);
                    }
                    if tys.iter().any(|t| matches!(t, DataType::DateTime)) {
                        return DataType::DateTime;
                    }
                    if tys.iter().any(|t| matches!(t, DataType::Date)) {
                        return DataType::Date;
                    }
                    if tys.iter().any(|t| matches!(t, DataType::Time)) {
                        return DataType::Time;
                    }
                    if tys.iter().any(|t| matches!(t, DataType::Double)) {
                        return DataType::Double;
                    }
                    if tys.iter().any(|t| matches!(t, DataType::Decimal { .. })) {
                        return DataType::Decimal { precision: 65, scale: 2 };
                    }
                    return DataType::BigInt;
                }
                "IFNULL" | "NULLIF" | "COALESCE" => {
                    for a in args {
                        if !matches!(a, Expr::Lit(Value::Null)) {
                            return infer_type(a, cols);
                        }
                    }
                    return DataType::VarChar(255);
                }
                "DATE" => return DataType::Date,
                "__CAST_TIME_FSP" => return DataType::Time,
                "__CAST_BINARY_LEN" => return DataType::Blob,
                "__CAST_UNSIGNED" => return DataType::Decimal { precision: 20, scale: 0 },
                "JSON_TYPE" | "JSON_EXTRACT" | "JSON_UNQUOTE" | "JSON_QUOTE" | "JSON_OBJECT"
                | "JSON_ARRAY" | "JSON_KEYS" | "JSON_PRETTY" => return DataType::VarChar(1024),
                "JSON_VALID" | "JSON_CONTAINS" | "JSON_OVERLAPS" | "JSON_LENGTH"
                | "JSON_DEPTH" => return DataType::BigInt,
                "TIME" => return DataType::Time,
                "FROM_UNIXTIME" | "STR_TO_DATE" => return DataType::VarChar(64),
                "FROM_BASE64" => return DataType::Blob,
                _ => {}
            }
            if upper == "@@MAX_STATEMENT_TIME" {
                return DataType::Double;
            }
            if upper == "CONNECTION_ID" || upper.starts_with("@@") {
                if matches!(
                    upper.as_str(),
                    "@@VERSION"
                        | "@@VERSION_COMMENT"
                        | "@@CHARACTER_SET_SERVER"
                        | "@@CHARACTER_SET_CLIENT"
                        | "@@CHARACTER_SET_CONNECTION"
                        | "@@CHARACTER_SET_RESULTS"
                        | "@@CHARACTER_SET_DATABASE"
                        | "@@COLLATION_SERVER"
                        | "@@COLLATION_CONNECTION"
                        | "@@COLLATION_DATABASE"
                        | "@@LC_MESSAGES"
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
        Expr::Row(_) => DataType::VarChar(255),
        Expr::Star => DataType::VarChar(1),
    }
}

pub(crate) fn frame_bound_text(b: &FrameBound) -> String {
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
        Expr::Row(items) => format!("({})", items.iter().map(expr_text).collect::<Vec<_>>().join(", ")),
        Expr::Col(name) => name.clone(),
        Expr::Star => "*".to_string(),
        Expr::Neg(inner) => {
            if matches!(&**inner, Expr::Neg(_)) {
                format!("-({})", expr_text(inner))
            } else {
                format!("-{}", expr_text(inner))
            }
        }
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

pub(crate) fn op_text(op: &BinOp) -> &'static str {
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

pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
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
