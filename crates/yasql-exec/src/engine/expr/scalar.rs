use super::*;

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
            other => {
                let text = other.to_text().unwrap_or_default();
                let cs = charset_for_expr_arg(args.first(), cols, session);
                let n = yasql_core::charset::encode_string(&cs, &text)
                    .map(|b| b.len())
                    .unwrap_or(text.len());
                Value::Int(n as i64)
            }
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
            Ok(Some(match yasql_core::types::normalize_date(&text) {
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
            if let Some(t) = yasql_core::types::normalize_time(&text) {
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
                None => expr_format_parts(parts),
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
                Value::Decimal(d, s) => yasql_core::types::decimal_f64(*d, *s).round() as i64,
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
                            Ok(Some(Value::Str(yasql_core::types::format_decimal(0, target as u8))))
                        } else {
                            Ok(Some(Value::Str(yasql_core::types::format_decimal(t, target as u8))))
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


fn charset_for_expr_arg(
    expr: Option<&Expr>,
    cols: &[Column],
    session: &Session,
) -> String {
    match expr {
        Some(Expr::Col(name)) => {
            if let Some(i) = find_column(cols, name) {
                if let Some(c) = cols.get(i) {
                    if !c.charset.is_empty() {
                        return c.charset.to_string();
                    }
                    if !c.collation.is_empty() {
                        if let Some(ci) = yasql_core::charset::find_collation(&c.collation) {
                            return ci.charset.to_string();
                        }
                    }
                }
            }
            session
                .system_vars
                .get("character_set_connection")
                .and_then(|v| v.to_text())
                .unwrap_or_else(|| "utf8mb4".to_string())
        }
        Some(Expr::Func(name, args)) if name.eq_ignore_ascii_case("__CONVERT_CHARSET") => args
            .get(1)
            .and_then(|a| match a {
                Expr::Lit(Value::Str(cs)) => Some(cs.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "utf8mb4".to_string()),
        _ => session
            .system_vars
            .get("character_set_connection")
            .and_then(|v| v.to_text())
            .unwrap_or_else(|| "utf8mb4".to_string()),
    }
}
