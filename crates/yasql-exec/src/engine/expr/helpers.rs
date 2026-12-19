use super::*;

pub(crate) fn like_match_escape(text: &str, pattern: &str, escape: Option<char>) -> bool {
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

pub(crate) fn json_value_from_operand(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Int(i) => serde_json::Value::Number((*i).into()),
        Value::Double(d) => serde_json::Number::from_f64(*d)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Decimal(d, s) => serde_json::Number::from_f64(yasql_core::types::decimal_f64(*d, *s))
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Str(s) => serde_json::from_str::<serde_json::Value>(s)
            .unwrap_or_else(|_| serde_json::Value::String(s.clone())),
        Value::Bytes(b) => serde_json::Value::String(String::from_utf8_lossy(b).into_owned()),
    }
}

pub(crate) fn json_path_get<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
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

pub(crate) fn json_contains(container: &serde_json::Value, cand: &serde_json::Value) -> bool {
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

pub(crate) fn json_overlaps(a: &serde_json::Value, b: &serde_json::Value) -> bool {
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

pub(crate) fn date_parts_of(v: &Value) -> Option<(i64, u32, u32, u32, u32, u32)> {
    let text = v.to_text()?;
    yasql_core::types::parse_datetime_parts(&text)
}

pub(crate) fn numeric_round_i64(v: &Value) -> i64 {
    match v {
        Value::Null => 0,
        Value::Int(i) => *i,
        Value::Double(d) => d.round() as i64,
        Value::Decimal(d, s) => (*d as f64 / 10f64.powi(*s as i32)).round() as i64,
        Value::Str(s) => s.trim().parse::<f64>().map(|f| f.round() as i64).unwrap_or(0),
        Value::Bytes(b) => String::from_utf8_lossy(b).trim().parse::<f64>().map(|f| f.round() as i64).unwrap_or(0),
    }
}

pub(crate) fn helpers_b64_encode(bytes: &[u8]) -> String {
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

pub(crate) fn helpers_b64_val(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub(crate) fn helpers_b64_decode(s: &str) -> Option<Vec<u8>> {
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

pub(crate) fn helpers_str_to_date(input: &str, fmt: &str) -> Option<(bool, bool, String)> {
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
    yasql_core::types::parse_datetime_parts(s)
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

pub(crate) fn expr_format_parts(p: (i64, u32, u32, u32, u32, u32)) -> String {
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
    expr_format_parts(parts)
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

pub(crate) fn parse_enum_labels(tn: &str) -> Vec<String> {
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

pub(crate) fn enum_set_coerce(v: Value, col: &Column, is_set: bool) -> Option<SqlResult<Value>> {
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
    if tn_low.starts_with("bit") {
        let bits = {
            let rest = tn_low.trim_start_matches("bit").trim();
            let rest = rest.trim_start_matches('(').trim_end_matches(')').trim();
            rest.parse::<usize>().unwrap_or(1).max(1)
        };
        let width = bits.div_ceil(8);
        if matches!(v, Value::Int(_)) {
            return Ok(v);
        }
        let bytes: Vec<u8> = match &v {
            Value::Bytes(b) => b.clone(),
            Value::Str(s) => {
                if let Some(hex) = s.trim().strip_prefix("0x").or_else(|| s.trim().strip_prefix("0X")) {
                    {
                        let mut h = hex.to_string();
                        if h.len() % 2 == 1 { h.insert(0, '0'); }
                        let mut raw = Vec::with_capacity(h.len() / 2);
                        let mut ok = true;
                        for i in (0..h.len()).step_by(2) {
                            match u8::from_str_radix(&h[i..i + 2], 16) {
                                Ok(b) => raw.push(b),
                                Err(_) => { ok = false; break; }
                            }
                        }
                        if ok { raw } else { s.as_bytes().to_vec() }
                    }
                } else {
                    let n = s.trim().parse::<u128>().unwrap_or(0);
                    n.to_be_bytes().to_vec()
                }
            }
            Value::Int(i) => (*i as i128).to_be_bytes().to_vec(),
            other => other.as_i64().unwrap_or(0).to_be_bytes().to_vec(),
        };
        let mut out = vec![0u8; width];
        let src = if bytes.len() > width { &bytes[bytes.len() - width..] } else { &bytes[..] };
        let off = width - src.len();
        out[off..].copy_from_slice(src);
        return Ok(Value::Bytes(out));
    }
    let is_set = tn_low.starts_with("set(");
    if let Some(res) = enum_set_coerce(v.clone(), col, is_set) {
        return res;
    }
    if tn_low == "year" || tn_low.starts_with("year(") {
        let n = match &v {
            Value::Int(i) => Some(*i),
            Value::Double(d) => Some(*d as i64),
            Value::Decimal(d, sc) => Some(yasql_core::types::decimal_f64(*d, *sc) as i64),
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
            Value::Decimal(d, s) => Value::Int(yasql_core::types::decimal_f64(d, s) as i64),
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
            Value::Decimal(d, s) => Value::Double(yasql_core::types::decimal_f64(d, s)),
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
            let normalized = yasql_core::types::normalize_date(&text).ok_or_else(|| {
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
            let normalized = yasql_core::types::normalize_datetime(&text).ok_or_else(|| {
                MysqlError::new(
                    1292,
                    "22007",
                    format!("Incorrect datetime value: '{}' for column '{}'", text, col.name),
                )
            })?;
            let normalized = yasql_core::types::truncate_temporal_fraction(
                &normalized,
                col.temporal_precision(),
            );
            Value::Str(normalized)
        }
        DataType::Time => {
            let text = v.to_text().unwrap_or_default();
            let normalized = yasql_core::types::normalize_time(&text).ok_or_else(|| {
                MysqlError::new(
                    1292,
                    "22007",
                    format!("Incorrect time value: '{}' for column '{}'", text, col.name),
                )
            })?;
            let precision = col.temporal_precision();
            let normalized = if precision == 0 {
                yasql_core::types::truncate_temporal_fraction(&normalized, 0)
            } else if normalized.contains('.') {
                yasql_core::types::truncate_temporal_fraction(&normalized, precision)
            } else {
                let mut out = normalized;
                out.push('.');
                for _ in 0..precision { out.push('0'); }
                out
            };
            Value::Str(normalized)
        }
        DataType::VarChar(n) => {
            let mut s = coerce_string_value(v, col)?;
            if col.type_name.to_ascii_lowercase().starts_with("char") {
                s = s.trim_end_matches(' ').to_string();
            }
            Value::Str(truncate_chars(&s, n as usize))
        }
        DataType::Text => Value::Str(coerce_string_value(v, col)?),
        DataType::Blob => {
            let mut bytes = match v {
                Value::Bytes(b) => b,
                Value::Str(s) => yasql_core::types::encode_blob_string(&s),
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


pub(crate) fn effective_column_charset(col: &Column) -> String {
    if !col.charset.is_empty() {
        return col.charset.to_string();
    }
    if !col.collation.is_empty() {
        if let Some(ci) = yasql_core::charset::find_collation(&col.collation) {
            return ci.charset.to_string();
        }
    }
    if matches!(col.ty, DataType::Blob) {
        "binary".to_string()
    } else {
        "utf8mb4".to_string()
    }
}

pub(crate) fn effective_column_collation(col: &Column) -> String {
    if matches!(col.ty, DataType::Blob) {
        return "binary".to_string();
    }
    if !col.collation.is_empty() {
        return col.collation.to_string();
    }
    if col.charset.is_empty() {
        return "utf8mb4_0900_bin".to_string();
    }
    let cs = effective_column_charset(col);
    yasql_core::charset::find_charset(&cs)
        .map(|c| c.default_collation.to_string())
        .unwrap_or_else(|| "utf8mb4_0900_bin".to_string())
}

fn coerce_string_value(v: Value, col: &Column) -> SqlResult<String> {
    let cs = effective_column_charset(col);
    let logical = match v {
        Value::Null => return Ok(String::new()),
        Value::Bytes(b) => yasql_core::charset::decode_bytes(&cs, &b)
            .map_err(|e| MysqlError::new(1366, "HY000", format!("Incorrect string value for column '{}': {}", col.name, e)))?,
        Value::Str(s) => {
            if cs.eq_ignore_ascii_case("binary") {
                // Text literal sent by a utf8mb4 connection: preserve its
                // exact UTF-8 bytes in the binary-charset value space.
                yasql_core::charset::decode_bytes("binary", s.as_bytes())
                    .map_err(|e| MysqlError::new(1366, "HY000", e.to_string()))?
            } else {
                s
            }
        }
        other => other.to_text().unwrap_or_default(),
    };
    yasql_core::charset::encode_string(&cs, &logical)
        .map_err(|e| MysqlError::new(1366, "HY000", format!("Incorrect string value for column '{}': {}", col.name, e)))?;
    Ok(logical)
}
