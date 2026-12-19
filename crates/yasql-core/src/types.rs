
//! Shared value / column / error types used by both the SQL engine and the
//! wire protocol layer.

use std::sync::Arc;
use std::cmp::Ordering;
use std::fmt;

// -- MySQL wire field type codes (shared with protocol/types) ----------------
pub const MYSQL_TYPE_DECIMAL: u8 = 0x00;
pub const MYSQL_TYPE_TINY: u8 = 0x01;
pub const MYSQL_TYPE_SHORT: u8 = 0x02;
pub const MYSQL_TYPE_LONG: u8 = 0x03;
pub const MYSQL_TYPE_FLOAT: u8 = 0x04;
pub const MYSQL_TYPE_DOUBLE: u8 = 0x05;
pub const MYSQL_TYPE_NULL: u8 = 0x06;
pub const MYSQL_TYPE_TIMESTAMP: u8 = 0x07;
pub const MYSQL_TYPE_LONGLONG: u8 = 0x08;
pub const MYSQL_TYPE_INT24: u8 = 0x09;
pub const MYSQL_TYPE_DATE: u8 = 0x0a;
pub const MYSQL_TYPE_TIME: u8 = 0x0b;
pub const MYSQL_TYPE_DATETIME: u8 = 0x0c;
pub const MYSQL_TYPE_YEAR: u8 = 0x0d;
pub const MYSQL_TYPE_NEWDATE: u8 = 0x0e;
pub const MYSQL_TYPE_VARCHAR: u8 = 0x0f;
pub const MYSQL_TYPE_BIT: u8 = 0x10;
pub const MYSQL_TYPE_NEWDECIMAL: u8 = 0xf6;
pub const MYSQL_TYPE_TINY_BLOB: u8 = 0xf9;
pub const MYSQL_TYPE_MEDIUM_BLOB: u8 = 0xfa;
pub const MYSQL_TYPE_LONG_BLOB: u8 = 0xfb;
pub const MYSQL_TYPE_BLOB: u8 = 0xfc;
pub const MYSQL_TYPE_VAR_STRING: u8 = 0xfd;
pub const MYSQL_TYPE_STRING: u8 = 0xfe;


/// A single SQL value. There is no decimal or date type: numbers are i64/f64
/// and everything textual (including dates) is a string.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Double(f64),
    /// Fixed-point decimal: unscaled digits + scale (12.34 => 1234, 2).
    Decimal(i128, u8),
    Str(String),
    /// Raw binary string (BLOB / BINARY / VARBINARY).
    Bytes(Vec<u8>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Double(d) => Some(*d as i64),
            Value::Decimal(d, scale) => Some(decimal_f64(*d, *scale) as i64),
            Value::Str(s) => parse_i64(s),
            Value::Bytes(b) => parse_i64(&String::from_utf8_lossy(b)),
            Value::Null => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Double(d) => Some(*d),
            Value::Decimal(d, scale) => Some(decimal_f64(*d, *scale)),
            Value::Str(s) => parse_f64(s),
            Value::Bytes(b) => parse_f64(&String::from_utf8_lossy(b)),
            Value::Null => None,
        }
    }

    /// MySQL text-protocol representation. `None` means SQL NULL.
    pub fn to_text(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Int(i) => Some(i.to_string()),
            Value::Double(d) => Some(format_double(*d)),
            Value::Decimal(digits, scale) => Some(format_decimal(*digits, *scale)),
            Value::Str(s) => Some(s.clone()),
            Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        }
    }

    /// Raw bytes for binary/text values (used by BLOB handling & protocol).
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            Value::Str(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    /// WHERE-clause truthiness: NULL and numeric zero are false.
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Int(i) => *i != 0,
            Value::Double(d) => *d != 0.0,
            Value::Decimal(d, _) => *d != 0,
            Value::Str(s) => match parse_f64(s) {
                Some(n) => n != 0.0,
                None => false,
            },
            Value::Bytes(b) => match parse_f64(&String::from_utf8_lossy(b)) {
                Some(n) => n != 0.0,
                None => false,
            },
        }
    }
}

/// Encode a blob string literal: chars in the private-use range
/// U+E000..U+E0FF map back to single raw bytes (used by COM_QUERY decoding for
/// non-UTF-8 byte payloads), everything else is encoded as UTF-8.
pub fn encode_blob_string(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut buf = [0u8; 4];
    for c in s.chars() {
        let u = c as u32;
        if (0xE000..=0xE0FF).contains(&u) {
            out.push((u - 0xE000) as u8);
        } else {
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    out
}

/// Print doubles without a trailing `.0` for integral values, like MySQL does.
/// Unscaled digits + scale -> f64.
pub fn decimal_f64(digits: i128, scale: u8) -> f64 {
    digits as f64 / 10f64.powi(scale as i32)
}

/// Unscaled digits + scale -> "12.34" style text (always `scale` decimals).
pub fn format_decimal(digits: i128, scale: u8) -> String {
    let negative = digits < 0;
    let mut abs = digits.unsigned_abs().to_string();
    if scale == 0 {
        return if negative { format!("-{}", abs) } else { abs };
    }
    while abs.len() <= scale as usize {
        abs.insert(0, '0');
    }
    let split = abs.len() - scale as usize;
    let out = format!("{}.{}", &abs[..split], &abs[split..]);
    if negative {
        format!("-{}", out)
    } else {
        out
    }
}

/// Parse text/number into (digits, scale), rounding to `scale` decimals.
pub fn parse_decimal(v: &Value, scale: u8) -> Option<i128> {
    let factor = 10i128.checked_pow(scale as u32)?;
    match v {
        Value::Int(i) => (*i as i128).checked_mul(factor),
        Value::Decimal(d, s) => rescale_decimal(*d, *s, scale),
        Value::Double(d) => {
            if !d.is_finite() {
                return None;
            }
            Some((d * factor as f64).round() as i128)
        }
        Value::Bytes(b) => parse_decimal(&Value::Str(String::from_utf8_lossy(b).into_owned()), scale),
        Value::Str(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            let negative = t.starts_with('-');
            let body = t.trim_start_matches(['-', '+']);
            let (int_part, frac_part) = match body.split_once('.') {
                Some((i, f)) => (i, f),
                None => (body, ""),
            };
            let int_digits: i128 = if int_part.is_empty() {
                0
            } else {
                int_part.parse().ok()?
            };
            let mut frac = String::from(frac_part);
            while frac.len() < scale as usize {
                frac.push('0');
            }
            let (keep, rest) = frac.split_at(scale as usize);
            let frac_digits: i128 = if keep.is_empty() { 0 } else { keep.parse().ok()? };
            let mut digits = int_digits.checked_mul(factor)?.checked_add(frac_digits)?;
            // round half away from zero on the first dropped digit
            if rest.chars().next().map(|c| c >= '5').unwrap_or(false) {
                digits += 1;
            }
            if negative {
                digits = -digits;
            }
            Some(digits)
        }
        Value::Null => None,
    }
}

fn rescale_decimal(digits: i128, from: u8, to: u8) -> Option<i128> {
    if from == to {
        return Some(digits);
    }
    if from < to {
        let factor = 10i128.checked_pow((to - from) as u32)?;
        digits.checked_mul(factor)
    } else {
        let factor = 10i128.checked_pow((from - to) as u32)?;
        let half = factor / 2;
        let sign = if digits < 0 { -1 } else { 1 };
        let abs = digits.unsigned_abs();
        let rounded = (abs + half as u128) / factor as u128;
        Some(rounded as i128 * sign)
    }
}

/// Parse `YYYY-MM-DD[ HH:MM:SS]` / `HH:MM:SS` into `(y, m, d, h, mi, s)`.
pub fn parse_datetime_parts(s: &str) -> Option<(i64, u32, u32, u32, u32, u32)> {
    fn valid(y: i64, m: u32, d: u32) -> bool {
        if !(1..=12).contains(&m) || d < 1 || y < 0 {
            return false;
        }
        let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        let dim = match m {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                if leap {
                    29
                } else {
                    28
                }
            }
            _ => 0,
        };
        d <= dim
    }
    fn two(s: &str) -> Option<u32> {
        s.parse::<u32>().ok()
    }
    fn compact(dp: &str) -> Option<(i64, u32, u32, u32, u32, u32)> {
        if !dp.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let n = dp.len();
        let parse_yy = |v: &str| -> Option<i64> {
            let yy: i64 = v.parse().ok()?;
            Some(if yy >= 70 { 1900 + yy } else { 2000 + yy })
        };
        let res = match n {
            5 | 6 => {
                let yy = parse_yy(&dp[0..2])?;
                let m = two(&dp[2..4])?;
                let d = two(&dp[4..])?;
                (yy, m, d, 0, 0, 0)
            }
            7 => {
                let yy = parse_yy(&dp[0..2])?;
                let m = two(&dp[2..4])?;
                let d = two(&dp[4..6])?;
                let hh = two(&dp[6..7])?;
                (yy, m, d, hh, 0, 0)
            }
            8 => {
                let y: i64 = dp[0..4].parse().ok()?;
                let m = two(&dp[4..6])?;
                let d = two(&dp[6..8])?;
                (y, m, d, 0, 0, 0)
            }
            9..=12 => {
                let yy = parse_yy(&dp[0..2])?;
                let m = two(&dp[2..4])?;
                let d = two(&dp[4..6])?;
                let rest = &dp[6..];
                let hh = if rest.len() >= 2 { two(&rest[0..2])? } else if rest.len() == 1 { two(rest)? } else { 0 };
                let mi = if rest.len() >= 4 {
                    two(&rest[2..4])?
                } else if rest.len() == 3 {
                    two(&rest[2..3])?
                } else {
                    0
                };
                let ss = if rest.len() >= 6 {
                    two(&rest[4..6])?
                } else if rest.len() == 5 {
                    two(&rest[4..5])?
                } else {
                    0
                };
                (yy, m, d, hh, mi, ss)
            }
            14 => {
                let y: i64 = dp[0..4].parse().ok()?;
                let m = two(&dp[4..6])?;
                let d = two(&dp[6..8])?;
                let hh = two(&dp[8..10])?;
                let mi = two(&dp[10..12])?;
                let ss = two(&dp[12..14])?;
                (y, m, d, hh, mi, ss)
            }
            _ => return None,
        };
        if !valid(res.0, res.1, res.2) || res.3 > 23 || res.4 > 59 || res.5 > 59 {
            return None;
        }
        Some(res)
    }

    let raw = s.trim();
    if raw.is_empty() {
        return None;
    }
    // Numeric/compact date forms, including a numeric string followed by a
    // fractional/extra part (e.g. 20200101123456.123456, 00200101.02.03).
    let compact_prefix = if let Some(pos) = raw.find('.') {
        let pre = &raw[..pos];
        let post = &raw[pos + 1..];
        if !pre.is_empty()
            && pre.chars().all(|c| c.is_ascii_digit())
            && post.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-')
        {
            Some(pre)
        } else {
            None
        }
    } else if raw.chars().all(|c| c.is_ascii_digit()) {
        Some(raw)
    } else {
        None
    };
    if let Some(pre) = compact_prefix {
        if let Some(p) = compact(pre) {
            return Some(p);
        }
    }
    // Dotted date/time form: YYYY.MM.DD[.HH.MM.SS[.ffffff]]
    if raw.contains('.') && raw.chars().all(|c| c.is_ascii_digit() || c == '.') {
        let parts: Vec<&str> = raw.split('.').collect();
        if parts.len() >= 3 && parts[0].len() == 4 {
            let y: i64 = parts[0].parse().ok()?;
            let m: u32 = parts[1].parse().ok()?;
            let d: u32 = parts[2].parse().ok()?;
            let hh: u32 = parts.get(3).map(|v| v.parse()).transpose().ok()?.unwrap_or(0);
            let mi: u32 = parts.get(4).map(|v| v.parse()).transpose().ok()?.unwrap_or(0);
            let ss: u32 = parts.get(5).map(|v| v.parse()).transpose().ok()?.unwrap_or(0);
            if valid(y, m, d) && hh <= 23 && mi <= 59 && ss <= 59 {
                return Some((y, m, d, hh, mi, ss));
            }
        }
    }
    // time-only literal
    if !raw.contains('-') && !raw.contains('/') && raw.contains(':') {
        let mut s_time = raw;
        if let Some(st) = s_time.strip_suffix(['Z', 'z']) {
            s_time = st;
        }
        let mut tp = s_time.split(':');
        let hh: u32 = tp.next()?.parse().ok()?;
        let mi: u32 = tp.next().unwrap_or("0").parse().ok()?;
        let ss: u32 = tp
            .next()
            .map(|v| v.split('.').next().unwrap_or("0").parse())
            .transpose()
            .ok()?
            .unwrap_or(0);
        if hh > 838 || mi > 59 || ss > 59 {
            return None;
        }
        return Some((0, 1, 1, hh, mi, ss));
    }
    if !raw.contains('-') && !raw.contains('/') {
        return None;
    }
    let (date_part, time_part) = match raw.split_once([' ', 'T']) {
        Some((d, t)) => (d, Some(t)),
        None => (raw, None),
    };
    let date_part = date_part.trim_end_matches(['Z', 'z']);
    let mut dp = date_part.split(['-', '/']);
    let mut y: i64 = dp.next()?.parse().ok()?;
    if date_part.split(['-', '/']).next().map(|v| v.len()).unwrap_or(0) == 2 {
        y = if y >= 70 { 1900 + y } else { 2000 + y };
    }
    let m: u32 = dp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(1);
    let d: u32 = dp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(1);
    if !valid(y, m, d) {
        return None;
    }
    let (mut hh, mut mi, mut ss) = (0u32, 0u32, 0u32);
    if let Some(t) = time_part {
        let mut t = t.trim();
        if let Some(stripped) = t.strip_suffix(['Z', 'z']) {
            t = stripped;
        } else if let Some(pos) = t.rfind(['+', '-']) {
            let tail = &t[pos + 1..];
            let ok = if let Some((h, m)) = tail.split_once(':') {
                !h.is_empty() && h.chars().all(|c| c.is_ascii_digit())
                    && !m.is_empty() && m.chars().all(|c| c.is_ascii_digit())
                    && h.len() <= 2 && m.len() == 2
            } else {
                (tail.len() == 2 || tail.len() == 4) && tail.chars().all(|c| c.is_ascii_digit())
            };
            if ok {
                t = &t[..pos];
            }
        }
        t = t.trim();
        let mut tp = t.split(':');
        hh = tp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(0);
        mi = tp.next().map(|v| v.parse()).transpose().ok()?.unwrap_or(0);
        ss = tp
            .next()
            .map(|v| v.split('.').next().unwrap_or("0").parse())
            .transpose()
            .ok()?
            .unwrap_or(0);
        if hh > 23 || mi > 59 || ss > 59 {
            return None;
        }
    }
    Some((y, m, d, hh, mi, ss))
}

pub fn format_parts(p: (i64, u32, u32, u32, u32, u32)) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        p.0, p.1, p.2, p.3, p.4, p.5
    )
}

pub fn normalize_date(s: &str) -> Option<String> {
    let p = parse_datetime_parts(s)?;
    Some(format!("{:04}-{:02}-{:02}", p.0, p.1, p.2))
}

fn frac_suffix(s: &str) -> String {
    // Only preserve fractional seconds when a time component is present.
    let pos = match s.rfind('.') {
        Some(p) => p,
        None => return String::new(),
    };
    if !s[..pos].contains(':') {
        return String::new();
    }
    let after = &s[pos + 1..];
    let digits: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .take(6)
        .collect();
    let rest = after[digits_len_prefix(after)..].trim();
    if !rest.is_empty() && !rest.starts_with(['+', '-', 'Z', 'z']) {
        return String::new();
    }
    let trimmed = digits.trim_end_matches('0');
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(".{}", trimmed)
    }
}

fn digits_len_prefix(s: &str) -> usize {
    s.char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

pub fn normalize_datetime(s: &str) -> Option<String> {
    let p = parse_datetime_parts(s)?;
    Some(format!("{}{}", format_parts(p), frac_suffix(s)))
}

pub fn normalize_time(s: &str) -> Option<String> {
    if let Some(p) = parse_time_parts(s) {
        let precision = p.frac_digits;
        return Some(format_time_parts(p, precision));
    }
    // Driver date-time parameters use a zero date prefix for time values.
    if let Some((_, time_part)) = s.rsplit_once(' ') {
        if let Some(p) = parse_time_parts(time_part) {
            let precision = p.frac_digits;
            return Some(format_time_parts(p, precision));
        }
    }
    if let Some((_, time_part)) = s.rsplit_once('T') {
        if let Some(p) = parse_time_parts(time_part) {
            let precision = p.frac_digits;
            return Some(format_time_parts(p, precision));
        }
    }
    // Date-only input (notably the driver's zero time parameter
    // "0000-00-00") casts to midnight.
    let trimmed = s.trim();
    if !trimmed.contains(':')
        && trimmed.split(['-', '/']).count() == 3
        && trimmed.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '/')
    {
        return Some("00:00:00".to_string());
    }
    let p = parse_datetime_parts(s)?;
    Some(format!(
        "{:02}:{:02}:{:02}{}",
        p.3,
        p.4,
        p.5,
        frac_suffix(s)
    ))
}

pub fn format_double(d: f64) -> String {
    if d.is_finite() && d.fract() == 0.0 && d.abs() < 1e15 {
        format!("{}", d as i64)
    } else {
        format!("{}", d)
    }
}

pub fn parse_i64(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<i64>().ok()
}

pub fn parse_f64(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<f64>().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    BigInt,
    Double,
    /// Fixed-point decimal with (precision, scale).
    Decimal { precision: u8, scale: u8 },
    VarChar(u32),
    Text,
    /// Raw binary string (BLOB family / BINARY / VARBINARY).
    Blob,
    Date,
    DateTime,
    Time,
}

impl DataType {
    /// MySQL column type code.
    pub fn mysql_type(&self) -> u8 {
        match self {
            DataType::Int => MYSQL_TYPE_LONG,
            DataType::BigInt => MYSQL_TYPE_LONGLONG,
            DataType::Double => MYSQL_TYPE_DOUBLE,
            DataType::Decimal { .. } => MYSQL_TYPE_NEWDECIMAL,
            DataType::VarChar(_) => MYSQL_TYPE_VAR_STRING,
            DataType::Text => MYSQL_TYPE_BLOB,
            DataType::Blob => MYSQL_TYPE_BLOB,
            DataType::Date => MYSQL_TYPE_DATE,
            DataType::DateTime => MYSQL_TYPE_DATETIME,
            DataType::Time => MYSQL_TYPE_TIME,
        }
    }

    pub fn column_length(&self) -> u32 {
        match self {
            DataType::Int => 11,
            DataType::BigInt => 20,
            DataType::Double => 22,
            DataType::Decimal { precision, .. } => (*precision as u32) + 2,
            DataType::VarChar(n) => (*n).max(1),
            DataType::Text => 65535,
            DataType::Blob => 65535,
            DataType::Date => 10,
            DataType::DateTime => 19,
            DataType::Time => 10,
        }
    }

    pub fn decimals(&self) -> u8 {
        match self {
            DataType::Double => 31,
            DataType::Decimal { scale, .. } => *scale,
            _ => 0,
        }
    }

    pub fn sql_name(&self) -> String {
        match self {
            DataType::Int => "int".to_string(),
            DataType::BigInt => "bigint".to_string(),
            DataType::Double => "double".to_string(),
            DataType::Decimal { precision, scale } => format!("decimal({},{})", precision, scale),
            DataType::VarChar(n) => format!("varchar({})", n),
            DataType::Text => "text".to_string(),
            DataType::Blob => "blob".to_string(),
            DataType::Date => "date".to_string(),
            DataType::DateTime => "datetime".to_string(),
            DataType::Time => "time".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// Table alias/name this column came from (empty for schema columns).
    /// Runtime only: never persisted.
    pub qualifier: Arc<str>,
    /// Full database.table qualifier of this column (runtime only).
    pub qualifier_full: Arc<str>,
    pub name: Arc<str>,
    pub ty: DataType,
    pub nullable: bool,
    pub auto_increment: bool,
    pub primary_key: bool,
    /// Column-level `UNIQUE` (folded into `TableSchema::uniques` when the table
    /// is created).
    pub unique: bool,
    pub default: Option<Value>,
    /// Declared SQL type spelling for SHOW CREATE/DESCRIBE/information_schema.
    pub type_name: Arc<str>,
    /// Column COMMENT text.
    pub comment: Arc<str>,
    /// Runtime-only: column is an original USING/NATURAL column kept for
    /// qualified references; hidden from SELECT * and unqualified lookup.
    pub merged_away: bool,
    /// Explicit column charset/collation (empty = inherit server default).
    pub charset: Arc<str>,
    pub collation: Arc<str>,
}

impl Column {
    pub fn new(name: &str, ty: DataType) -> Column {
        Column {
            qualifier: Arc::from(""),
            qualifier_full: Arc::from(""),
            name: Arc::from(name),
            ty,
            nullable: true,
            auto_increment: false,
            primary_key: false,
            unique: false,
            default: None,
            type_name: Arc::from(""),
            comment: Arc::from(""),
            merged_away: false,
            charset: Arc::from(""),
            collation: Arc::from(""),
        }
    }

    pub fn with_flags(name: &str, ty: DataType, nullable: bool, auto_increment: bool) -> Column {
        Column {
            qualifier: Arc::from(""),
            qualifier_full: Arc::from(""),
            name: Arc::from(name),
            ty,
            nullable,
            auto_increment,
            primary_key: false,
            unique: false,
            default: None,
            type_name: Arc::from(""),
            comment: Arc::from(""),
            merged_away: false,
            charset: Arc::from(""),
            collation: Arc::from(""),
        }
    }
}

/// Parsed declared type spelling helpers used by MySQL wire metadata.
impl Column {
    pub fn declared_type_parts(&self) -> (String, Vec<u32>) {
        let raw = self.type_name.to_string();
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return (String::new(), Vec::new());
        }
        let base: String = lower
            .chars()
            .take_while(|c| c.is_ascii_alphabetic() || *c == '_')
            .collect();
        let mut nums = Vec::new();
        if let Some(open) = lower.find('(') {
            if let Some(close_rel) = lower[open + 1..].find(')') {
                let inner = &lower[open + 1..open + 1 + close_rel];
                for part in inner.split(',') {
                    if let Ok(n) = part.trim().parse::<u32>() {
                        nums.push(n);
                    }
                }
            }
        }
        (base, nums)
    }

    pub fn is_unsigned_column(&self) -> bool {
        self.type_name
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| w == "unsigned")
    }

    pub fn declared_type_name(&self) -> String {
        self.declared_type_parts().0
    }

    pub fn temporal_precision(&self) -> u8 {
        let base = self.declared_type_name();
        if matches!(base.as_str(), "datetime" | "timestamp" | "time") {
            self.declared_type_parts().1.first().copied().unwrap_or(0).min(6) as u8
        } else {
            0
        }
    }

    pub fn mysql_field_type(&self) -> u8 {
        let base = self.declared_type_name();
        if !base.is_empty() {
            match base.as_str() {
                "tinyint" | "bool" | "boolean" => return MYSQL_TYPE_TINY,
                "smallint" | "int2" => return MYSQL_TYPE_SHORT,
                "mediumint" => return MYSQL_TYPE_INT24,
                "int" | "integer" | "int4" => return MYSQL_TYPE_LONG,
                "bigint" | "int8" => return MYSQL_TYPE_LONGLONG,
                "float" | "real" => return MYSQL_TYPE_FLOAT,
                "double" => return MYSQL_TYPE_DOUBLE,
                "decimal" | "numeric" | "fixed" => return MYSQL_TYPE_NEWDECIMAL,
                "char" | "character" | "nchar" | "binary" | "enum" | "set" => {
                    return MYSQL_TYPE_STRING
                }
                "varchar" | "nvarchar" | "varbinary" => return MYSQL_TYPE_VAR_STRING,
                "text" | "tinytext" | "mediumtext" | "longtext" | "json" | "geometry"
                | "blob" | "tinyblob" | "mediumblob" | "longblob" => return MYSQL_TYPE_BLOB,
                "bit" => return MYSQL_TYPE_BIT,
                "date" => return MYSQL_TYPE_DATE,
                "datetime" => return MYSQL_TYPE_DATETIME,
                "timestamp" => return MYSQL_TYPE_TIMESTAMP,
                "time" => return MYSQL_TYPE_TIME,
                "year" => return MYSQL_TYPE_YEAR,
                _ => {}
            }
        }
        self.ty.mysql_type()
    }

    pub fn mysql_column_length(&self) -> u32 {
        let (base, nums) = self.declared_type_parts();
        match base.as_str() {
            "tinyint" | "bool" | "boolean" => nums.first().copied().unwrap_or(4),
            "smallint" | "int2" => nums.first().copied().unwrap_or(6),
            "mediumint" => nums.first().copied().unwrap_or(9),
            "int" | "integer" | "int4" => nums.first().copied().unwrap_or(11),
            "bigint" | "int8" => nums.first().copied().unwrap_or(20),
            "year" => nums.first().copied().unwrap_or(4),
            "bit" => nums.first().copied().unwrap_or(1),
            "char" | "character" | "nchar" | "binary" | "varchar" | "nvarchar"
            | "varbinary" => nums.first().copied().unwrap_or(1),
            "decimal" | "numeric" | "fixed" => {
                let p = nums.first().copied().unwrap_or(10);
                let sc = nums.get(1).copied().unwrap_or(0);
                p + if self.is_unsigned_column() { 0 } else { 1 }
                    + if sc > 0 { 1 } else { 0 }
            }
            "datetime" | "timestamp" => {
                let prec = nums.first().copied().unwrap_or(0);
                19 + if prec > 0 { 1 + prec } else { 0 }
            }
            "time" => {
                let prec = nums.first().copied().unwrap_or(0);
                10 + if prec > 0 { 1 + prec } else { 0 }
            }
            "date" => 10,
            "text" | "tinytext" | "mediumtext" | "longtext" | "blob" | "tinyblob"
            | "mediumblob" | "longblob" | "json" | "geometry" => 65535,
            "enum" | "set" => self.type_name.len().max(1) as u32,
            _ => self.ty.column_length(),
        }
    }

    pub fn mysql_decimals(&self) -> u8 {
        let (base, nums) = self.declared_type_parts();
        match base.as_str() {
            "decimal" | "numeric" | "fixed" => {
                nums.get(1).copied().unwrap_or(0).min(30) as u8
            }
            "float" | "real" | "double" => {
                if nums.len() >= 2 {
                    nums[1].min(30) as u8
                } else {
                    31
                }
            }
            "datetime" | "timestamp" | "time" => {
                nums.first().copied().unwrap_or(0).min(6) as u8
            }
            _ => self.ty.decimals(),
        }
    }

    pub fn is_blob_type(&self) -> bool {
        let base = self.declared_type_name();
        matches!(
            base.as_str(),
            "blob" | "tinyblob" | "mediumblob" | "longblob"
        ) || (base.is_empty() && matches!(self.ty, DataType::Blob))
    }

    pub fn is_text_type(&self) -> bool {
        let base = self.declared_type_name();
        matches!(
            base.as_str(),
            "text" | "tinytext" | "mediumtext" | "longtext"
        ) || (base.is_empty() && matches!(self.ty, DataType::Text))
    }

    pub fn is_binary_string_type(&self) -> bool {
        let base = self.declared_type_name();
        matches!(
            base.as_str(),
            "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "bit"
        ) || self.charset.eq_ignore_ascii_case("binary")
    }

    pub fn is_string_metadata_type(&self) -> bool {
        let base = self.declared_type_name();
        matches!(
            base.as_str(),
            "char" | "character" | "nchar" | "varchar" | "nvarchar" | "text" | "tinytext"
                | "mediumtext" | "longtext" | "enum" | "set" | "json"
        ) || (base.is_empty() && matches!(self.ty, DataType::VarChar(_) | DataType::Text))
    }
}

/// `HH:MM:SS[.ffffff]` with optional sign and MySQL's up to 838 hours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeParts {
    pub negative: bool,
    pub hours: u32,
    pub minutes: u32,
    pub seconds: u32,
    pub micros: u32,
    pub frac_digits: usize,
}

pub fn parse_time_parts(s: &str) -> Option<TimeParts> {
    let raw = s.trim();
    if raw.is_empty() {
        return None;
    }
    let negative = raw.starts_with('-');
    let body = raw.trim_start_matches(['-', '+']);
    let (clock, frac) = match body.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (body, None),
    };
    if frac.map(|f| !f.chars().all(|c| c.is_ascii_digit())).unwrap_or(false) {
        return None;
    }
    let mut parts = clock.split(':');
    let hours: u32 = parts.next()?.parse().ok()?;
    let minutes: u32 = parts.next()?.parse().ok()?;
    let seconds: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || minutes > 59 || seconds > 59 || hours > 838 {
        return None;
    }
    if hours == 838 && (minutes > 59 || seconds > 59) {
        return None;
    }
    let frac_digits = frac.map(|f| f.len().min(6)).unwrap_or(0);
    let micros = if let Some(f) = frac {
        let mut v: String = f.chars().take(6).collect();
        while v.len() < 6 {
            v.push('0');
        }
        v.parse().ok()?
    } else {
        0
    };
    Some(TimeParts {
        negative,
        hours,
        minutes,
        seconds,
        micros,
        frac_digits,
    })
}

pub fn format_time_parts(p: TimeParts, precision: usize) -> String {
    let mut out = format!(
        "{}{:02}:{:02}:{:02}",
        if p.negative { "-" } else { "" },
        p.hours,
        p.minutes,
        p.seconds
    );
    if precision > 0 {
        let digits = format!("{:06}", p.micros);
        let keep = digits.len().min(precision);
        out.push('.');
        out.push_str(&digits[..keep]);
        for _ in keep..precision {
            out.push('0');
        }
    }
    out
}

pub fn truncate_temporal_fraction(s: &str, precision: u8) -> String {
    let Some(pos) = s.rfind('.') else {
        if precision > 0 {
            let mut out = s.to_string();
            out.push('.');
            for _ in 0..precision {
                out.push('0');
            }
            return out;
        }
        return s.to_string();
    };
    let before = &s[..pos];
    let after = &s[pos + 1..];
    if precision == 0 {
        return before.to_string();
    }
    let digits: String = after.chars().take(precision as usize).collect();
    let mut out = format!("{}.{}", before, digits);
    for _ in digits.len()..precision as usize {
        out.push('0');
    }
    out
}

/// Parse `YYYY-MM-DD[ HH:MM:SS[.ffffff]]` preserving fractional seconds.
pub fn parse_datetime_with_frac(s: &str) -> Option<(i64, u32, u32, u32, u32, u32, u32)> {
    let p = parse_datetime_parts(s)?;
    let micros = match s.rfind('.') {
        Some(frac_pos) => {
            let digits: String = s[frac_pos + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .take(6)
                .collect();
            let mut v = digits;
            while v.len() < 6 {
                v.push('0');
            }
            v.parse().ok()?
        }
        None => 0,
    };
    Some((p.0, p.1, p.2, p.3, p.4, p.5, micros))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FkAction {
    Restrict,
    NoAction,
    Cascade,
    SetNull,
}

impl FkAction {
    pub fn as_sql(self) -> &'static str {
        match self {
            FkAction::Restrict => "RESTRICT",
            FkAction::NoAction => "NO ACTION",
            FkAction::Cascade => "CASCADE",
            FkAction::SetNull => "SET NULL",
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            FkAction::Restrict => 0,
            FkAction::NoAction => 1,
            FkAction::Cascade => 2,
            FkAction::SetNull => 3,
        }
    }

    pub fn from_u8(v: u8) -> Option<FkAction> {
        match v {
            0 => Some(FkAction::Restrict),
            1 => Some(FkAction::NoAction),
            2 => Some(FkAction::Cascade),
            3 => Some(FkAction::SetNull),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_delete: FkAction,
    pub on_update: FkAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationLevel {
    ReadUncommitted,
    ReadCommitted,
    #[default]
    RepeatableRead,
    Serializable,
}

impl IsolationLevel {
    pub fn as_mysql(self) -> &'static str {
        match self {
            IsolationLevel::ReadUncommitted => "READ-UNCOMMITTED",
            IsolationLevel::ReadCommitted => "READ-COMMITTED",
            IsolationLevel::RepeatableRead => "REPEATABLE-READ",
            IsolationLevel::Serializable => "SERIALIZABLE",
        }
    }

    pub fn from_mysql(s: &str) -> Option<IsolationLevel> {
        let up = s.trim().to_ascii_uppercase().replace([' ', '_'], "-");
        match up.as_str() {
            "READ-UNCOMMITTED" => Some(IsolationLevel::ReadUncommitted),
            "READ-COMMITTED" => Some(IsolationLevel::ReadCommitted),
            "REPEATABLE-READ" => Some(IsolationLevel::RepeatableRead),
            "SERIALIZABLE" => Some(IsolationLevel::Serializable),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            IsolationLevel::ReadUncommitted => 0,
            IsolationLevel::ReadCommitted => 1,
            IsolationLevel::RepeatableRead => 2,
            IsolationLevel::Serializable => 3,
        }
    }

    pub fn from_u8(v: u8) -> Option<IsolationLevel> {
        match v {
            0 => Some(IsolationLevel::ReadUncommitted),
            1 => Some(IsolationLevel::ReadCommitted),
            2 => Some(IsolationLevel::RepeatableRead),
            3 => Some(IsolationLevel::Serializable),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MysqlError {
    pub code: u16,
    pub state: &'static str,
    pub msg: String,
}

impl MysqlError {
    pub fn new(code: u16, state: &'static str, msg: impl Into<String>) -> MysqlError {
        MysqlError {
            code,
            state,
            msg: msg.into(),
        }
    }

    pub fn syntax(msg: impl Into<String>) -> MysqlError {
        MysqlError::new(1064, "42000", msg)
    }
}

impl fmt::Display for MysqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ERROR {} ({}): {}", self.code, self.state, self.msg)
    }
}

impl std::error::Error for MysqlError {}

/// Return a static SQLSTATE spelling for protocol error packets.
pub fn static_sqlstate(state: &str) -> &'static str {
    match state.to_ascii_uppercase().as_str() {
        "45000" => "45000",
        "45001" => "45001",
        "10000" => "10000",
        "42000" => "42000",
        "HY000" => "HY000",
        "25000" => "25000",
        "23000" => "23000",
        "02000" => "02000",
        "01000" => "01000",
        "08000" => "08000",
        "21000" => "21000",
        "22000" => "22000",
        "24000" => "24000",
        "28000" => "28000",
        _ => "45000",
    }
}

pub type SqlResult<T> = Result<T, MysqlError>;

/// Numeric-or-text comparison, mirroring MySQL's loose coercion rules.
pub fn cmp_values(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Decimal(x, sx), Value::Decimal(y, sy)) => {
            if sx == sy {
                Some(x.cmp(y))
            } else if *sx < *sy {
                let factor = 10i128.checked_pow((*sy - *sx) as u32)?;
                x.checked_mul(factor).map(|v| v.cmp(y))
            } else {
                let factor = 10i128.checked_pow((*sx - *sy) as u32)?;
                y.checked_mul(factor).map(|v| x.cmp(&v))
            }
        }
        (Value::Decimal(x, s), Value::Int(y)) => {
            let factor = 10i128.checked_pow(*s as u32)?;
            if let Some(ys) = (*y as i128).checked_mul(factor) {
                Some(x.cmp(&ys))
            } else {
                decimal_f64(*x, *s).partial_cmp(&(*y as f64))
            }
        }
        (Value::Int(x), Value::Decimal(y, s)) => {
            let factor = 10i128.checked_pow(*s as u32)?;
            if let Some(xs) = (*x as i128).checked_mul(factor) {
                Some(xs.cmp(y))
            } else {
                (*x as f64).partial_cmp(&decimal_f64(*y, *s))
            }
        }
        (Value::Decimal(x, s), other) => decimal_f64(*x, *s).partial_cmp(&other.as_f64()?),
        (other, Value::Decimal(y, s)) => other.as_f64()?.partial_cmp(&decimal_f64(*y, *s)),
        (Value::Double(x), Value::Double(y)) => x.partial_cmp(y),
        (Value::Int(x), Value::Double(y)) => (*x as f64).partial_cmp(y),
        (Value::Double(x), Value::Int(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Str(x), Value::Str(y)) => match (parse_f64(x), parse_f64(y)) {
            (Some(nx), Some(ny)) if looks_numeric(x) && looks_numeric(y) => nx.partial_cmp(&ny),
            _ => Some(x.cmp(y)),
        },
        (Value::Bytes(x), Value::Bytes(y)) => Some(x.cmp(y)),
        (Value::Bytes(x), Value::Str(y)) => Some(x.as_slice().cmp(y.as_bytes())),
        (Value::Str(x), Value::Bytes(y)) => Some(x.as_bytes().cmp(y.as_slice())),
        (Value::Bytes(x), other) => {
            let st = String::from_utf8_lossy(x);
            if looks_numeric(&st) {
                parse_f64(&st).and_then(|n| n.partial_cmp(&other.as_f64()?))
            } else {
                Some(st.as_ref().cmp(other.to_text().unwrap_or_default().as_str()))
            }
        }
        (other, Value::Bytes(y)) => {
            let st = String::from_utf8_lossy(y);
            if looks_numeric(&st) {
                other.as_f64().and_then(|n| n.partial_cmp(&parse_f64(&st)?))
            } else {
                Some(other.to_text().unwrap_or_default().as_str().cmp(st.as_ref()))
            }
        }
        (Value::Str(s), other) => {
            let n = parse_f64(s).unwrap_or(0.0);
            n.partial_cmp(&other.as_f64()?)
        }
        (other, Value::Str(s)) => {
            let n = parse_f64(s).unwrap_or(0.0);
            other.as_f64()?.partial_cmp(&n)
        }
    }
}

/// Whether a string should take part in a numeric comparison (MySQL style:
/// "12abc" is numeric-ish and coerces to 12).
pub fn looks_numeric(s: &str) -> bool {
    let t = s.trim_start();
    let mut chars = t.chars();
    match chars.next() {
        Some(c) if c.is_ascii_digit() => true,
        Some('+') | Some('-') => matches!(chars.next(), Some(c) if c.is_ascii_digit() || c == '.'),
        Some('.') => matches!(chars.next(), Some(c) if c.is_ascii_digit()),
        _ => false,
    }
}

enum PatTok {
    Lit(char),
    Any,
    One,
}

/// `LIKE` pattern matching with `%`, `_` and `\` escapes.
pub fn like_match(text: &str, pattern: &str) -> bool {
    let mut toks: Vec<PatTok> = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(n) => toks.push(PatTok::Lit(n)),
                None => toks.push(PatTok::Lit('\\')),
            },
            '%' => toks.push(PatTok::Any),
            '_' => toks.push(PatTok::One),
            other => toks.push(PatTok::Lit(other)),
        }
    }

    let t: Vec<char> = text.chars().collect();
    // dp[j] == the current text prefix matches the first j pattern tokens
    let mut dp = vec![false; toks.len() + 1];
    dp[0] = true;
    for j in 1..=toks.len() {
        if matches!(toks[j - 1], PatTok::Any) {
            dp[j] = dp[j - 1];
        }
    }
    for i in 1..=t.len() {
        let mut next = vec![false; toks.len() + 1];
        for j in 1..=toks.len() {
            next[j] = match toks[j - 1] {
                PatTok::Any => next[j - 1] || dp[j],
                PatTok::One => dp[j - 1],
                PatTok::Lit(c) => dp[j - 1] && c == t[i - 1],
            };
        }
        dp = next;
    }
    dp[toks.len()]
}
