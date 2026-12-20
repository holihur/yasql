use super::*;

pub(crate) fn weekday_index(y: i64, m: u32, d: u32) -> i64 {
    // Monday=0..Sunday=6
    (days_from_civil(y, m, d) + 3).rem_euclid(7)
}

pub(crate) fn eval_extra_scalar_fn(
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
                | "JSON_PRETTY" | "JSON_SCHEMA_VALID" | "JSON_SCHEMA_VALIDATION_REPORT"
                | "JSON_STORAGE_FREE" | "JSON_STORAGE_SIZE"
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
        "BIT_COUNT" => {
            let binary_wrapped = args.first().map(|e| match e {
                Expr::Func(n, _) => n.eq_ignore_ascii_case("__BINARY"),
                _ => false,
            }).unwrap_or(false);
            let v = av!(0)?;
            Ok(Some(match v {
                Value::Null => Value::Null,
                Value::Bytes(b) => {
                    let n: i64 = b.iter().map(|x| x.count_ones() as i64).sum();
                    Value::Int(n)
                }
                other if binary_wrapped => {
                    let text = other.to_text().unwrap_or_default();
                    let n: i64 = text.as_bytes().iter().map(|x| x.count_ones() as i64).sum();
                    Value::Int(n)
                }
                other => Value::Int((numeric_round_i64(&other) as u64).count_ones() as i64),
            }))
        }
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
            Ok(Some(match yasql_sql::parser::decode_hex(&s) {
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
                Value::Decimal(d, s) => yasql_core::types::decimal_f64(*d, *s).trunc() as i128,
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
                Value::Str(s) => yasql_core::types::encode_blob_string(&s),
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
            Ok(Some(Value::Str(format!(
                "{}{:02}:{:02}:{:02}.{}",
                if neg { "-" } else { "" },
                h,
                m,
                s,
                take
            ))))
        }
        "__CAST_DATETIME_FSP" => {
            let v = av!(0)?;
            let fsp = av!(1)?.as_i64().unwrap_or(0).clamp(0, 6) as usize;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let txt = v.to_text().unwrap_or_default();
            let Some(normalized) = yasql_core::types::normalize_datetime(&txt) else {
                return Ok(Some(Value::Null));
            };
            if fsp == 0 {
                return Ok(Some(Value::Str(
                    yasql_core::types::truncate_temporal_fraction(&normalized, 0),
                )));
            }
            let base = yasql_core::types::truncate_temporal_fraction(&normalized, 0);
            let frac_digits = normalized
                .split_once('.')
                .map(|(_, f)| f.chars().take(6).collect::<String>())
                .unwrap_or_default();
            let mut padded = frac_digits;
            while padded.len() < 6 { padded.push('0'); }
            Ok(Some(Value::Str(format!("{}.{}", base, &padded[..fsp]))))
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
            let e = args.first().cloned().unwrap_or(Expr::Lit(Value::Null));
            let (cs, _) = expr_charset_collation(&e, cols, session);
            Ok(Some(Value::Str(cs)))
        }
        "COLLATION" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let e = args.first().cloned().unwrap_or(Expr::Lit(Value::Null));
            let (_, coll) = expr_charset_collation(&e, cols, session);
            Ok(Some(Value::Str(coll)))
        }
        "COERCIBILITY" => {
            let e = args.first().cloned().unwrap_or(Expr::Lit(Value::Null));
            let c = match &e {
                Expr::Func(n, _) if n.eq_ignore_ascii_case("__COLLATE") => 0,
                Expr::Col(_) => 2,
                _ => 4,
            };
            Ok(Some(Value::Int(c)))
        }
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
            Ok(Some(Value::Str(expr_format_parts(p))))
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
            Ok(Some(Value::Str(expr_format_parts(p))))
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

        "RAND" => {
            let seed = if args.is_empty() {
                None
            } else {
                let v = av!(0)?;
                if v.is_null() {
                    Some(0)
                } else {
                    Some(match v {
                        Value::Int(i) => i,
                        Value::Double(d) => d as i64,
                        Value::Decimal(d, sc) => yasql_core::types::decimal_f64(d, sc) as i64,
                        Value::Str(s) => s.trim().parse::<i64>().unwrap_or(0),
                        Value::Bytes(b) => String::from_utf8_lossy(&b).trim().parse::<i64>().unwrap_or(0),
                        Value::Null => 0,
                    })
                }
            };
            Ok(Some(Value::Double(rand_value(seed))))
        }
        "CRC32" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let text = v.to_text().unwrap_or_default();
            let crc = yasql_storage_api::record::crc32(text.as_bytes());
            Ok(Some(Value::Int(crc as i64)))
        }
        "BIN" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let n = numeric_round_i64(&v);
            Ok(Some(Value::Str(format!("{:b}", n as u64))))
        }
        "TIMEDIFF" => {
            let a = av!(0)?;
            let b = av!(1)?;
            if a.is_null() || b.is_null() {
                return Ok(Some(Value::Null));
            }
            let pa = date_parts_of(&a);
            let pb = date_parts_of(&b);
            let (Some(pa), Some(pb)) = (pa, pb) else {
                return Ok(Some(Value::Null));
            };
            let sec_a = days_from_civil(pa.0, pa.1, pa.2) * 86400
                + pa.3 as i64 * 3600 + pa.4 as i64 * 60 + pa.5 as i64;
            let sec_b = days_from_civil(pb.0, pb.1, pb.2) * 86400
                + pb.3 as i64 * 3600 + pb.4 as i64 * 60 + pb.5 as i64;
            let diff = sec_a - sec_b;
            let neg = diff < 0;
            let x = diff.unsigned_abs();
            let days = x / 86400;
            let rem = x % 86400;
            let mut out = format!(
                "{}{:02}:{:02}:{:02}",
                if neg { "-" } else { "" },
                rem / 3600,
                (rem % 3600) / 60,
                rem % 60
            );
            if days > 0 {
                out = format!(
                    "{}{} {:02}:{:02}:{:02}",
                    if neg { "-" } else { "" },
                    days,
                    rem / 3600,
                    (rem % 3600) / 60,
                    rem % 60
                );
            }
            Ok(Some(Value::Str(out)))
        }
        "WEEK" | "WEEKOFYEAR" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            if p.0 == 0 {
                return Ok(Some(Value::Int(if upper == "WEEKOFYEAR" { 52 } else { 1 })));
            }
            let d = days_from_civil(p.0, p.1, p.2);
            if upper == "WEEKOFYEAR" {
                let dow = (d + 3).rem_euclid(7); // Monday=0
                let thursday = d + (3 - dow);
                let (ty, _, _) = civil_from_days(thursday);
                let jan1 = days_from_civil(ty, 1, 1);
                let week = (thursday - jan1) / 7 + 1;
                Ok(Some(Value::Int(week)))
            } else {
                let doy = d - days_from_civil(p.0, 1, 1);
                let wday_sun0 = (d + 4).rem_euclid(7); // Sunday=0
                let week = (doy + 7 - wday_sun0) / 7;
                Ok(Some(Value::Int(week)))
            }
        }
        "SOUNDEX" => {
            let s = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            Ok(Some(Value::Str(soundex(&s))))
        }
        "UUID_SHORT" => {
            use std::sync::atomic::{AtomicU64, Ordering as AOrd};
            static SHORT_SEQ: AtomicU64 = AtomicU64::new(1);
            let seq = SHORT_SEQ.fetch_add(1, AOrd::Relaxed);
            let server_id = session
                .system_vars
                .get("server_id")
                .and_then(|v| v.as_i64())
                .unwrap_or(1) as u64 & 0xff;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_micros() as u64)
                .unwrap_or(0);
            let low = ((now & 0x00ff_ffff_ffff) << 16) | (seq & 0xffff);
            let val = (server_id << 56) | (low & 0x00ff_ffff_ffff_ffff);
            Ok(Some(Value::Int(val.max(1) as i64)))
        }
        "FOUND_ROWS" => Ok(Some(Value::Int(session.last_found_rows as i64))),
        "LAST_INSERT_ID" => {
            if args.is_empty() {
                return Ok(Some(Value::Int(session.last_insert_id as i64)));
            }
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            if let Some(i) = v.as_i64() {
                session.last_insert_id = i.max(0) as u64;
            }
            Ok(Some(v))
        }
        "LOAD_FILE" => {
            let v = av!(0)?;
            let _ = v;
            Ok(Some(Value::Null))
        }
        "NAME_CONST" => {
            if args.len() != 2 {
                return Err(MysqlError::new(
                    1582,
                    "42000",
                    "incorrect parameter count in the call to native function NAME_CONST",
                ));
            }
            let is_const_lit = |e: &Expr| -> bool {
                matches!(e, Expr::Lit(_))
                    || matches!(e, Expr::Func(n, inner)
                        if inner.len() == 1
                            && matches!(inner.first(), Some(Expr::Lit(_)))
                            && (n.eq_ignore_ascii_case("DATE")
                                || n.eq_ignore_ascii_case("TIME")
                                || n.eq_ignore_ascii_case("TIMESTAMP")))
            };
            if !is_const_lit(&args[0]) || !is_const_lit(&args[1]) {
                return Err(MysqlError::new(
                    1582,
                    "42000",
                    "incorrect arguments to: NAME_CONST",
                ));
            }
            Ok(Some(av!(1)?))
        }
        "RANDOM_BYTES" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let n = v.as_i64().unwrap_or(0);
            if !(1..=1024).contains(&n) {
                return Err(MysqlError::new(
                    1582,
                    "42000",
                    "Incorrect length value for RANDOM_BYTES",
                ));
            }
            Ok(Some(Value::Bytes(random_bytes(n as usize))))
        }
        "ELT" => {
            let idx = av!(0)?;
            if idx.is_null() {
                return Ok(Some(Value::Null));
            }
            let i = idx.as_i64().unwrap_or(0);
            if i < 1 || i as usize >= args.len() {
                return Ok(Some(Value::Null));
            }
            Ok(Some(arg_value(access, args, i as usize, cols, row, session)?))
        }
        "FIELD" => {
            let needle = av!(0)?;
            if needle.is_null() {
                return Ok(Some(Value::Int(0)));
            }
            for i in 1..args.len() {
                let v = av!(i)?;
                if v.is_null() {
                    continue;
                }
                let eq = match (&needle, &v) {
                    (Value::Int(a), Value::Int(b)) => a == b,
                    (Value::Double(a), Value::Double(b)) => a == b,
                    (Value::Str(a), Value::Str(b)) => a == b,
                    _ => {
                        cmp_values(&needle, &v) == Some(Ordering::Equal)
                            || needle.to_text() == v.to_text()
                    }
                };
                if eq {
                    return Ok(Some(Value::Int(i as i64)));
                }
            }
            Ok(Some(Value::Int(0)))
        }
        "VALUES" => Ok(Some(Value::Null)),
        "CONVERT_TZ" => {
            let dt = av!(0)?;
            if dt.is_null() {
                return Ok(Some(Value::Null));
            }
            let from = tv!(1)?;
            let to = tv!(2)?;
            let (Some(from), Some(to)) = (from, to) else {
                return Ok(Some(Value::Null));
            };
            let parse_tz = |z: &str| -> Option<i64> {
                let z = z.trim();
                if z.eq_ignore_ascii_case("UTC") || z == "SYSTEM" {
                    return Some(0);
                }
                let sign = match z.as_bytes().first()? {
                    b'+' => 1i64,
                    b'-' => -1i64,
                    _ => return None,
                };
                let rest = &z[1..];
                let (h, m) = rest.split_once(':')?;
                let h: i64 = h.parse().ok()?;
                let m: i64 = m.parse().ok()?;
                Some(sign * (h * 3600 + m * 60))
            };
            let (Some(fo), Some(tt)) = (parse_tz(&from), parse_tz(&to)) else {
                return Ok(Some(Value::Null));
            };
            let Some(p) = date_parts_of(&dt) else {
                return Ok(Some(Value::Null));
            };
            let secs = days_from_civil(p.0, p.1, p.2) * 86400
                + p.3 as i64 * 3600 + p.4 as i64 * 60 + p.5 as i64
                + (tt - fo);
            let days = secs.div_euclid(86400);
            let rem = secs.rem_euclid(86400);
            let (y, m, d) = civil_from_days(days);
            Ok(Some(Value::Str(format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60
            ))))
        }
        "GET_LOCK" => {
            let name = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let _ = av!(1)?;
            let mut map = lock_map().lock().unwrap_or_else(|e| e.into_inner());
            if map.contains_key(&name) {
                return Ok(Some(Value::Int(1)));
            }
            map.insert(name, session.conn_id);
            Ok(Some(Value::Int(1)))
        }
        "IS_FREE_LOCK" => {
            let name = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let map = lock_map().lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(Value::Int(if map.contains_key(&name) { 0 } else { 1 })))
        }
        "IS_USED_LOCK" => {
            let name = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let map = lock_map().lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(match map.get(&name) {
                Some(_) => Value::Int(1),
                None => Value::Null,
            }))
        }
        "RELEASE_LOCK" => {
            let name = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let mut map = lock_map().lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(Value::Int(if map.remove(&name).is_some() { 1 } else { 0 })))
        }
        "RELEASE_ALL_LOCKS" => {
            let mut map = lock_map().lock().unwrap_or_else(|e| e.into_inner());
            let removed = map.len();
            map.clear();
            Ok(Some(Value::Int(removed as i64)))
        }
        "ST_GEOMFROMTEXT" => {
            let srid = if args.len() > 1 {
                av!(1)?.as_i64().unwrap_or(0)
            } else {
                0
            };
            if srid < 0 || srid > u32::MAX as i64 {
                return Err(MysqlError::new(3548, "HY000", format!("Invalid SRID: {}", srid)));
            }
            Err(MysqlError::new(
                3548,
                "HY000",
                format!("There is no SRID associated with geometry for SRID {}", srid),
            ))
        }
        "JSON_PRETTY" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let root: serde_json::Value = match serde_json::from_str(&v.to_text().unwrap_or_default()) {
                Ok(x) => x,
                Err(_) => return Ok(Some(Value::Null)),
            };
            Ok(Some(Value::Str(
                serde_json::to_string_pretty(&root).unwrap_or_default(),
            )))
        }
        "JSON_TABLE" => Ok(Some(Value::Null)),
        "JSON_SEARCH" => {
            let doc = av!(0)?;
            let mode = tv!(1)?.unwrap_or_default().to_ascii_lowercase();
            let needle = tv!(2)?.unwrap_or_default();
            if doc.is_null() {
                return Ok(Some(Value::Null));
            }
            let mut extra_null = false;
            for i in 3..args.len() {
                if av!(i)?.is_null() {
                    extra_null = true;
                    break;
                }
            }
            if extra_null {
                return Ok(Some(Value::Null));
            }
            let root: serde_json::Value = match serde_json::from_str(&doc.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            fn find_paths(v: &serde_json::Value, needle: &str, base: &str, out: &mut Vec<String>) {
                match v {
                    serde_json::Value::String(s) if s == needle => out.push(base.to_string()),
                    serde_json::Value::Array(a) => {
                        for (i, item) in a.iter().enumerate() {
                            find_paths(item, needle, &format!("{}[{}]", base, i), out);
                        }
                    }
                    serde_json::Value::Object(o) => {
                        for (k, item) in o {
                            find_paths(item, needle, &format!("{}.{}", base, k), out);
                        }
                    }
                    _ => {}
                }
            }
            let mut paths = Vec::new();
            find_paths(&root, &needle, "$", &mut paths);
            if paths.is_empty() {
                return Ok(Some(Value::Null));
            }
            if mode == "all" {
                let arr: Vec<serde_json::Value> = paths
                    .into_iter()
                    .map(serde_json::Value::String)
                    .collect();
                return Ok(Some(Value::Str(
                    serde_json::to_string(&serde_json::Value::Array(arr)).unwrap_or_default(),
                )));
            }
            Ok(Some(Value::Str(
                serde_json::to_string(&serde_json::Value::String(paths[0].clone()))
                    .unwrap_or_default(),
            )))
        }
        "JSON_VALUE" => {
            let doc = av!(0)?;
            if doc.is_null() {
                return Ok(Some(Value::Null));
            }
            let path = tv!(1)?.unwrap_or_else(|| "$".to_string());
            let root: serde_json::Value = match serde_json::from_str(&doc.to_text().unwrap_or_default()) {
                Ok(v) => v,
                Err(_) => return Ok(Some(Value::Null)),
            };
            let Some(found) = json_path_get(&root, &path) else {
                return Ok(Some(Value::Null));
            };
            if args.len() > 2 {
                let ret = tv!(2)?.unwrap_or_default().to_ascii_lowercase();
                match ret.as_str() {
                    "signed" | "unsigned" | "integer" => {
                        let n = match found {
                            serde_json::Value::Number(n) => n.as_i64(),
                            serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
                            _ => None,
                        };
                        return Ok(Some(n.map(Value::Int).unwrap_or(Value::Null)));
                    }
                    "double" | "decimal" => {
                        let n = match found {
                            serde_json::Value::Number(n) => n.as_f64(),
                            serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
                            _ => None,
                        };
                        return Ok(Some(n.map(Value::Double).unwrap_or(Value::Null)));
                    }
                    "char" | "varchar" | "text" => {
                        return Ok(Some(Value::Str(
                            serde_json::to_string(found).unwrap_or_default(),
                        )));
                    }
                    _ => {}
                }
            }
            Ok(Some(Value::Str(serde_json::to_string(found).unwrap_or_default())))
        }
        "REGEXP_LIKE" | "REGEXP_INSTR" | "REGEXP_SUBSTR" | "REGEXP_REPLACE" => {
            let text = match tv!(0)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let pat = match tv!(1)? {
                Some(s) => s,
                None => return Ok(Some(Value::Null)),
            };
            let map_err = |e: String| MysqlError::new(1139, "42000", e);
            match upper {
                "REGEXP_LIKE" => {
                    let v = regex_like(&text, &pat).map_err(map_err)?;
                    Ok(Some(Value::Int(v as i64)))
                }
                "REGEXP_INSTR" => {
                    let v = regex_instr(&text, &pat).map_err(map_err)?;
                    Ok(Some(Value::Int(v)))
                }
                "REGEXP_SUBSTR" => {
                    let v = regex_substr(&text, &pat).map_err(map_err)?;
                    Ok(Some(match v {
                        Some(s) => Value::Str(s),
                        None => Value::Null,
                    }))
                }
                _ => {
                    let repl = match tv!(2)? {
                        Some(s) => s,
                        None => return Ok(Some(Value::Null)),
                    };
                    let v = regex_replace(&text, &pat, &repl).map_err(map_err)?;
                    Ok(Some(Value::Str(v)))
                }
            }
        }
        "IS_UUID" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let ok = v
                .to_text()
                .map(|s| parse_uuid_text(&s).is_some())
                .unwrap_or(false);
            Ok(Some(Value::Int(ok as i64)))
        }
        "UUID_TO_BIN" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(s) = v.to_text() else {
                return Err(MysqlError::new(1411, "HY000", "Invalid UUID string"));
            };
            let Some(mut bytes) = parse_uuid_text(&s) else {
                return Err(MysqlError::new(1411, "HY000", "Invalid UUID string"));
            };
            let swap = if args.len() > 1 {
                let sw = av!(1)?;
                !sw.is_null() && sw.as_i64().unwrap_or(0) != 0
            } else {
                false
            };
            if swap {
                bytes = uuid_to_bin_swap(bytes);
            }
            Ok(Some(Value::Bytes(bytes.to_vec())))
        }
        "BIN_TO_UUID" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let raw: Vec<u8> = match &v {
                Value::Bytes(b) => b.clone(),
                Value::Str(s) => s.as_bytes().to_vec(),
                _ => return Err(MysqlError::new(1411, "HY000", "Invalid UUID string")),
            };
            if raw.len() != 16 {
                return Err(MysqlError::new(1411, "HY000", "Invalid UUID string"));
            }
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&raw);
            let swap = if args.len() > 1 {
                let sw = av!(1)?;
                !sw.is_null() && sw.as_i64().unwrap_or(0) != 0
            } else {
                false
            };
            if swap {
                bytes = bin_to_uuid_swap(bytes);
            }
            Ok(Some(Value::Str(format_uuid_bytes(&bytes))))
        }
        "SHA1" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let text = v.to_text().unwrap_or_default();
            Ok(Some(Value::Str(yasql_ir::sha1_hex(text.as_bytes()))))
        }
        "MD5" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let text = v.to_text().unwrap_or_default();
            Ok(Some(Value::Str(md5_hex(text.as_bytes()))))
        }
        "SHA2" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let bits = if args.len() > 1 { av!(1)?.as_i64().unwrap_or(256) } else { 256 };
            let text = v.to_text().unwrap_or_default();
            let digest = match bits {
                0 | 256 => yasql_ir::sha256_hex(text.as_bytes()),
                _ => return Ok(Some(Value::Null)),
            };
            Ok(Some(Value::Str(digest)))
        }
        "TO_DAYS" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let Some(p) = date_parts_of(&v) else {
                return Ok(Some(Value::Null));
            };
            Ok(Some(Value::Int(days_from_civil(p.0, p.1, p.2) + 719528)))
        }
        "FROM_DAYS" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let n = v.as_i64().unwrap_or(0);
            if n <= 0 {
                return Ok(Some(Value::Null));
            }
            let (y, m, d) = civil_from_days(n - 719528);
            Ok(Some(Value::Str(format!("{:04}-{:02}-{:02}", y, m, d))))
        }
        "ICU_VERSION" => Ok(Some(Value::Str("73.1".to_string()))),
        "COMPRESS" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let bytes = match v {
                Value::Bytes(b) => b,
                other => other.to_text().unwrap_or_default().into_bytes(),
            };
            Ok(Some(Value::Bytes(mysql_compress(&bytes))))
        }
        "UNCOMPRESS" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let bytes = match v {
                Value::Bytes(b) => b,
                Value::Str(s) => s.into_bytes(),
                _ => return Ok(Some(Value::Null)),
            };
            Ok(Some(match mysql_uncompress(&bytes) {
                Some(out) => Value::Bytes(out),
                None => Value::Null,
            }))
        }
        "UNCOMPRESSED_LENGTH" => {
            let v = av!(0)?;
            if v.is_null() {
                return Ok(Some(Value::Null));
            }
            let bytes = match v {
                Value::Bytes(b) => b,
                Value::Str(s) => s.into_bytes(),
                _ => return Ok(Some(Value::Null)),
            };
            Ok(Some(match mysql_uncompressed_length(&bytes) {
                Some(n) => Value::Int(n as i64),
                None => Value::Null,
            }))
        }
        _ => Ok(None),
    }
}


fn lock_map() -> &'static std::sync::Mutex<std::collections::HashMap<String, u32>> {
    static LOCKS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u32>>> =
        std::sync::OnceLock::new();
    LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn parse_uuid_text(s: &str) -> Option<[u8; 16]> {
    let t = s.trim();
    let t = t.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(t);
    let hex: String = t.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    if t.len() == 36 {
        let b = t.as_bytes();
        let dash_positions = [8usize, 13, 18, 23];
        for pos in dash_positions {
            if b.get(pos) != Some(&b'-') {
                return None;
            }
        }
    } else if t.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    let val = |c: u8| -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => 0,
        }
    };
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        *slot = (val(pair[0]) << 4) | val(pair[1]);
    }
    Some(out)
}

fn bin_to_uuid_swap(b: [u8; 16]) -> [u8; 16] {
    let mut out = b;
    out[0..4].copy_from_slice(&b[4..8]);
    out[4..6].copy_from_slice(&b[2..4]);
    out[6..8].copy_from_slice(&b[0..2]);
    out
}

fn uuid_to_bin_swap(b: [u8; 16]) -> [u8; 16] {
    let mut out = b;
    out[0..2].copy_from_slice(&b[6..8]);
    out[2..4].copy_from_slice(&b[4..6]);
    out[4..8].copy_from_slice(&b[0..4]);
    out
}

fn format_uuid_bytes(b: &[u8; 16]) -> String {
    let hx = |slice: &[u8]| -> String {
        slice.iter().map(|x| format!("{:02x}", x)).collect()
    };
    format!(
        "{}-{}-{}-{}-{}",
        hx(&b[0..4]),
        hx(&b[4..6]),
        hx(&b[6..8]),
        hx(&b[8..10]),
        hx(&b[10..16])
    )
}
