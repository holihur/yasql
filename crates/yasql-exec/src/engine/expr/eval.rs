use super::*;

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
            let conn_coll = connection_collation(session);
            let m = if let Some(coll) = resolve_collation(l, pat, cols, &conn_coll)? {
                yasql_core::charset::like_match_collation(&text, &pattern, Some('\\'), &coll).map_err(map_charset_err)?
            } else {
                like_match(&text, &pattern)
            };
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
                let conn_coll = connection_collation(session);
                if cmp_expr_values(left, item, &lv, &iv, cols, &conn_coll)? == Some(Ordering::Equal) {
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
            let conn_coll = connection_collation(session);
            let ge_lo = cmp_expr_values(v, lo, &vv, &lov, cols, &conn_coll)?
                .map(|o| o != Ordering::Less)
                .unwrap_or(false);
            let le_hi = cmp_expr_values(v, hi, &vv, &hiv, cols, &conn_coll)?
                .map(|o| o != Ordering::Greater)
                .unwrap_or(false);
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
                            let conn_coll = connection_collation(session);
                            cmp_expr_values(op, cond, &a, &b, cols, &conn_coll)? == Some(Ordering::Equal)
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
        Expr::Default => Err(MysqlError::syntax("DEFAULT is not allowed in this context")),
        Expr::Subquery(sel) => eval_scalar_subquery(access, session, sel, cols, row),
        Expr::InSubquery { lhs, sub, negated } => {
            eval_in_subquery(access, session, lhs, sub, *negated, cols, row)
        }
        Expr::UserVar(name) => Ok(match session.user_vars.get(name).cloned() {
            Some(Value::Decimal(digits, scale)) => {
                Value::Str(yasql_core::types::format_decimal(digits, scale))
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
pub(crate) fn temporal_compact_number(s: &str) -> Option<f64> {
    if !s.contains(['-', '/', ':', ' ', 'T']) {
        return None;
    }
    let p = yasql_core::types::parse_datetime_parts(s)?;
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

pub(crate) fn numeric_text_of(v: &Value) -> String {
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
            match yasql_core::types::parse_decimal(&Value::Str(txt), *scale) {
                Some(digits) => Value::Decimal(digits, *scale),
                None => Value::Decimal(0, *scale),
            }
        }
        DataType::Date => {
            let txt = v.to_text().unwrap_or_default();
            if txt.chars().all(|c| c.is_ascii_digit()) && txt.len() > 8 {
                return Value::Null;
            }
            match yasql_core::types::normalize_date(&txt) {
                Some(x) => Value::Str(x),
                None => Value::Null,
            }
        }
        DataType::DateTime => {
            let txt = v.to_text().unwrap_or_default();
            match yasql_core::types::normalize_datetime(&txt) {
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
            match yasql_core::types::normalize_time(&txt) {
                Some(x) => Value::Str(x),
                None => Value::Null,
            }
        }
        DataType::VarChar(n) => {
            let s = v.to_text().unwrap_or_default();
            let out: String = s.chars().take(*n as usize).collect();
            Value::Str(out)
        }
        DataType::Text => Value::Str(v.to_text().unwrap_or_default()),
        DataType::Blob => Value::Bytes(match v {
            Value::Bytes(b) => b,
            Value::Str(s) => yasql_core::types::encode_blob_string(&s),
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

pub(crate) fn connection_collation(session: &Session) -> String {
    session
        .system_vars
        .get("collation_connection")
        .and_then(|v| v.to_text())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| yasql_core::charset::DEFAULT_COLLATION.to_string())
}

fn is_string_result_function(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "UPPER"
            | "UCASE"
            | "LOWER"
            | "LCASE"
            | "CONCAT"
            | "CONCAT_WS"
            | "TRIM"
            | "TRIM_EXT"
            | "LTRIM"
            | "RTRIM"
            | "SUBSTRING"
            | "SUBSTR"
            | "MID"
            | "LEFT"
            | "RIGHT"
            | "REPLACE"
            | "REVERSE"
            | "LPAD"
            | "RPAD"
            | "INSERT"
            | "REPEAT"
            | "SPACE"
            | "FORMAT"
            | "QUOTE"
            | "EXPORT_SET"
            | "MAKE_SET"
            | "CHAR"
            | "IFNULL"
            | "COALESCE"
            | "IF"
    )
}

fn combine_collation(
    best: &mut Option<(String, u8)>,
    cand: (String, u8),
) -> SqlResult<()> {
    match best {
        None => {
            *best = Some(cand);
            Ok(())
        }
        Some((bc, bco)) => {
            let (c, co) = cand;
            if co < *bco {
                *best = Some((c, co));
            } else if co == *bco && !bc.eq_ignore_ascii_case(&c) {
                return Err(MysqlError::new(
                    1267,
                    "HY000",
                    format!(
                        "Illegal mix of collations ({}, IMPLICIT) and ({}, IMPLICIT) for operation",
                        bc, c
                    ),
                ));
            }
            Ok(())
        }
    }
}

fn collation_with_coercibility(
    e: &Expr,
    cols: &[Column],
    conn_coll: &str,
) -> SqlResult<Option<(String, u8)>> {
    match e {
        Expr::Col(name) => {
            if let Some(c) = find_column(cols, name).and_then(|i| cols.get(i)) {
                let is_string = matches!(c.ty, DataType::VarChar(_) | DataType::Text);
                if is_string {
                    let coll = if c.collation.is_empty() {
                        crate::engine::expr::effective_column_collation(c)
                    } else {
                        c.collation.to_string()
                    };
                    if !coll.is_empty() {
                        return Ok(Some((coll, 2)));
                    }
                }
            }
            Ok(None)
        }
        Expr::Lit(Value::Str(_)) => Ok(Some((conn_coll.to_string(), 4))),
        Expr::Cast(inner, _) => collation_with_coercibility(inner, cols, conn_coll),
        Expr::Func(name, args) if name.eq_ignore_ascii_case("__COLLATE") => {
            Ok(args.get(1).and_then(|a| match a {
                Expr::Lit(Value::Str(c)) => Some((c.clone(), 0)),
                _ => None,
            }))
        }
        Expr::Func(name, args) if name.eq_ignore_ascii_case("__CONVERT_CHARSET") => {
            if let Some(Expr::Lit(Value::Str(cs))) = args.get(1) {
                if let Some(info) = yasql_core::charset::find_charset(cs)
                    .filter(|c| c.supported)
                {
                    let coll = if info.name == "binary" {
                        "binary".to_string()
                    } else {
                        info.default_collation.to_string()
                    };
                    return Ok(Some((coll, 2)));
                }
            }
            Ok(None)
        }
        Expr::Func(name, _) if name.eq_ignore_ascii_case("__BINARY") => {
            Ok(Some(("binary".to_string(), 2)))
        }
        Expr::Func(name, args) if is_string_result_function(name) => {
            let mut best: Option<(String, u8)> = None;
            for arg in args {
                if let Some(c) = collation_with_coercibility(arg, cols, conn_coll)? {
                    combine_collation(&mut best, c)?;
                }
            }
            Ok(best)
        }
        _ => Ok(None),
    }
}

fn resolve_collation(
    l: &Expr,
    r: &Expr,
    cols: &[Column],
    conn_coll: &str,
) -> SqlResult<Option<String>> {
    let lc = collation_with_coercibility(l, cols, conn_coll)?;
    let rc = collation_with_coercibility(r, cols, conn_coll)?;
    let mut best: Option<(String, u8)> = None;
    if let Some(c) = lc {
        combine_collation(&mut best, c)?;
    }
    if let Some(c) = rc {
        combine_collation(&mut best, c)?;
    }
    Ok(best.map(|(c, _)| c))
}

pub(crate) fn expr_charset_collation(
    e: &Expr,
    cols: &[Column],
    session: &Session,
) -> (String, String) {
    let conn_cs = session
        .system_vars
        .get("character_set_connection")
        .and_then(|v| v.to_text())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "utf8mb4".to_string());
    let conn_coll = session
        .system_vars
        .get("collation_connection")
        .and_then(|v| v.to_text())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            yasql_core::charset::find_charset(&conn_cs)
                .map(|c| c.default_collation.to_string())
                .unwrap_or_else(|| "utf8mb4_0900_bin".to_string())
        });
    let connection = || (conn_cs.clone(), conn_coll.clone());
    match e {
        Expr::Col(name) => {
            if let Some(i) = find_column(cols, name) {
                if let Some(c) = cols.get(i) {
                    if matches!(
                        c.ty,
                        DataType::Int
                            | DataType::BigInt
                            | DataType::Double
                            | DataType::Decimal { .. }
                            | DataType::Date
                            | DataType::DateTime
                            | DataType::Time
                    ) {
                        return ("binary".to_string(), "binary".to_string());
                    }
                    return (
                        crate::engine::expr::effective_column_charset(c),
                        crate::engine::expr::effective_column_collation(c),
                    );
                }
            }
            connection()
        }
        Expr::Lit(Value::Str(_)) => connection(),
        Expr::Lit(Value::Bytes(_)) | Expr::Lit(Value::Int(_)) | Expr::Lit(Value::Double(_))
        | Expr::Lit(Value::Decimal(..)) | Expr::Lit(Value::Null) => {
            ("binary".to_string(), "binary".to_string())
        }
        Expr::Func(name, args) if name.eq_ignore_ascii_case("__CONVERT_CHARSET") => {
            if let Some(Expr::Lit(Value::Str(cs))) = args.get(1) {
                if let Some(info) = yasql_core::charset::find_charset(cs) {
                    return (
                        info.name.to_string(),
                        info.default_collation.to_string(),
                    );
                }
            }
            connection()
        }
        Expr::Func(name, args) if name.eq_ignore_ascii_case("__COLLATE") => {
            if let Some(Expr::Lit(Value::Str(coll))) = args.get(1) {
                if let Some(ci) = yasql_core::charset::find_collation(coll) {
                    return (ci.charset.to_string(), ci.name.to_string());
                }
            }
            connection()
        }
        Expr::Func(name, _) if name.eq_ignore_ascii_case("__BINARY") => {
            ("binary".to_string(), "binary".to_string())
        }
        Expr::Cast(inner, _) => expr_charset_collation(inner, cols, session),
        _ => connection(),
    }
}

pub(crate) fn collation_for_expr(
    e: &Expr,
    cols: &[Column],
    conn_coll: &str,
) -> SqlResult<Option<String>> {
    Ok(collation_with_coercibility(e, cols, conn_coll)?.map(|(c, _)| c))
}

pub(crate) fn collation_dedup_key(
    value: &Value,
    expr: &Expr,
    cols: &[Column],
    conn_coll: &str,
) -> SqlResult<String> {
    if let (Some(coll), Value::Str(text)) = (collation_for_expr(expr, cols, conn_coll)?, value) {
        let norm = yasql_core::charset::normalize_collation(text, &coll)
            .map_err(map_charset_err)?;
        return Ok(format!("c\u{1f}{}\u{1f}{}", coll, norm));
    }
    Ok(dedup_key(value))
}

pub(crate) fn cmp_expr_values(
    left_expr: &Expr,
    right_expr: &Expr,
    left: &Value,
    right: &Value,
    cols: &[Column],
    conn_coll: &str,
) -> SqlResult<Option<Ordering>> {
    if let (Value::Str(ls), Value::Str(rs)) = (left, right) {
        if let Some(coll) = resolve_collation(left_expr, right_expr, cols, conn_coll)? {
            return yasql_core::charset::compare_collation(ls, rs, &coll)
                .map(Some)
                .map_err(map_charset_err);
        }
    }
    Ok(cmp_values(left, right))
}

pub(crate) fn map_charset_err(e: yasql_core::charset::CharsetError) -> MysqlError {
    let code = match e {
        yasql_core::charset::CharsetError::UnknownCharset(_) | yasql_core::charset::CharsetError::UnsupportedCharset(_) => 1115,
        yasql_core::charset::CharsetError::UnknownCollation(_) | yasql_core::charset::CharsetError::UnsupportedCollation(_) => 1273,
        _ => 1105,
    };
    MysqlError::new(code, "HY000", e.to_string())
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
    if let (Value::Str(ls), Value::Str(rs)) = (&lv, &rv) {
        let conn_coll = connection_collation(session);
        if let Some(coll) = resolve_collation(l, r, cols, &conn_coll)? {
            let o = yasql_core::charset::compare_collation(ls, rs, &coll).map_err(map_charset_err)?;
            return Ok(Value::Int(pred(o) as i64));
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
    if args.iter().any(|a| matches!(a, Expr::Star)) {
        let upper = name.to_ascii_uppercase();
        if is_aggregate_name(&upper) && upper != "COUNT" {
            return Err(MysqlError::syntax(format!(
                "You have an error in your SQL syntax near '{}(*)'",
                upper
            )));
        }
        return Err(MysqlError::syntax(format!(
            "You have an error in your SQL syntax near '{}'",
            name
        )));
    }
    if is_aggregate_name(name) {
        return Err(MysqlError::new(
            1111,
            "HY000",
            "Invalid use of group function",
        ));
    }
    if name.eq_ignore_ascii_case("__COLLATE") {
        let v = eval_expr(
            access,
            args.first().ok_or_else(|| MysqlError::syntax("COLLATE requires an expression"))?,
            cols,
            row,
            session,
        )?;
        if let Some(Expr::Lit(Value::Str(coll))) = args.get(1) {
            yasql_core::charset::find_collation(coll)
                .filter(|c| c.supported)
                .ok_or_else(|| MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", coll)))?;
        } else {
            return Err(MysqlError::syntax("COLLATE requires a collation name"));
        }
        return Ok(v);
    }
    if name.eq_ignore_ascii_case("__CONVERT_CHARSET") {
        let v = eval_expr(access, args.first().ok_or_else(|| MysqlError::syntax("CONVERT requires an expression"))?, cols, row, session)?;
        let cs = match args.get(1) {
            Some(Expr::Lit(Value::Str(s))) => s.clone(),
            _ => return Err(MysqlError::syntax("CONVERT requires a character set")),
        };
        let info = yasql_core::charset::find_charset(&cs)
            .filter(|c| c.supported)
            .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", cs)))?;
        return match v {
            Value::Str(s) => {
                if info.name == "binary" {
                    let src_cs = expr_charset_collation(args.first().unwrap_or(&Expr::Lit(Value::Null)), cols, session).0;
                    let bytes = yasql_core::charset::encode_string(&src_cs, &s)
                        .or_else(|_| yasql_core::charset::encode_string("utf8mb4", &s))
                        .map_err(|e| MysqlError::new(1366, "HY000", e.to_string()))?;
                    return yasql_core::charset::decode_bytes("binary", &bytes)
                        .map(Value::Str)
                        .map_err(|e| MysqlError::new(1366, "HY000", e.to_string()));
                }
                match yasql_core::charset::encode_string(info.name, &s) {
                    Ok(_) => Ok(Value::Str(s)),
                    Err(e) => Err(MysqlError::new(1366, "HY000", e.to_string())),
                }
            }
            Value::Bytes(b) => yasql_core::charset::decode_bytes(info.name, &b)
                .map(Value::Str)
                .map_err(|e| MysqlError::new(1366, "HY000", e.to_string())),
            other => Ok(other),
        };
    }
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
        "@@LICENSE" => Ok(Value::Str("GPL".to_string())),
        "@@PERFORMANCE_SCHEMA" => Ok(Value::Int(0)),
        "@@QUERY_CACHE_TYPE" => Ok(Value::Str("OFF".to_string())),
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
        "@@FOREIGN_KEY_CHECKS" => Ok(session
            .system_vars
            .get("foreign_key_checks")
            .cloned()
            .unwrap_or(Value::Int(1))),
        "@@UNIQUE_CHECKS" => Ok(session
            .system_vars
            .get("unique_checks")
            .cloned()
            .unwrap_or(Value::Int(1))),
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
