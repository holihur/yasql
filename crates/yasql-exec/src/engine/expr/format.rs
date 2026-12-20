use super::*;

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
                | "BIT_LENGTH" | "BIT_COUNT" | "FIND_IN_SET" | "STRCMP" | "COERCIBILITY"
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
                            if yasql_core::types::decimal_f64(*d, *sc).abs() >= 1e100 {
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
                "__CAST_DATETIME_FSP" => return DataType::DateTime,
                "__CAST_BINARY_LEN" => return DataType::Blob,
                "__CAST_UNSIGNED" => return DataType::Decimal { precision: 20, scale: 0 },
                "JSON_TYPE" | "JSON_EXTRACT" | "JSON_UNQUOTE" | "JSON_QUOTE" | "JSON_OBJECT"
                | "JSON_ARRAY" | "JSON_KEYS" | "JSON_PRETTY" => return DataType::VarChar(1024),
                "JSON_VALID" | "JSON_CONTAINS" | "JSON_OVERLAPS" | "JSON_LENGTH"
                | "JSON_DEPTH" | "IS_UUID" | "CRC32" | "FOUND_ROWS"
                | "TO_DAYS" | "WEEK" | "WEEKOFYEAR" | "FIELD"
                | "GET_LOCK" | "IS_FREE_LOCK" | "IS_USED_LOCK" | "RELEASE_LOCK"
                | "RELEASE_ALL_LOCKS" | "UNCOMPRESSED_LENGTH" => return DataType::BigInt,
                "UUID_SHORT" => return DataType::BigInt,
                "RAND" => return DataType::Double,
                "COMPRESS" | "UNCOMPRESS" | "RANDOM_BYTES" | "UUID_TO_BIN" => return DataType::Blob,
                "NAME_CONST" => {
                    return args.get(1).map(|a| infer_type(a, cols)).unwrap_or(DataType::VarChar(255));
                }
                "FIRST" | "LAST" => {
                    return args.first().map(|a| infer_type(a, cols)).unwrap_or(DataType::VarChar(255));
                }
                "ELT" => {
                    return args.get(1).map(|a| infer_type(a, cols)).unwrap_or(DataType::VarChar(255));
                }
                "JSON_VALUE" => {
                    if let Some(Expr::Lit(Value::Str(t))) = args.get(2) {
                        match t.to_ascii_lowercase().as_str() {
                            "signed" | "unsigned" | "integer" => return DataType::BigInt,
                            "double" | "decimal" => return DataType::Double,
                            _ => return DataType::VarChar(1024),
                        }
                    }
                    return DataType::VarChar(1024);
                }
                "JSON_SEARCH" | "JSON_ARRAYAGG" => return DataType::VarChar(1024),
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
                        | "@@LICENSE"
                        | "@@QUERY_CACHE_TYPE"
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
        Expr::Default => DataType::VarChar(255),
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
        Expr::Default => "DEFAULT".to_string(),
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
        Value::Decimal(digits, scale) => yasql_core::types::format_decimal(*digits, *scale),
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
    substitute_placeholders_from(sql, params, 0)
}

/// Replace `?` placeholders starting at global parameter index `params_start`.
pub fn substitute_placeholders_from(sql: &str, params: &[Value], params_start: usize) -> String {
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
                    params.get(params_start + p).unwrap_or(&Value::Null),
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
