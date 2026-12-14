//! Shared value / column / error types used by both the SQL engine and the
//! wire protocol layer.

use std::cmp::Ordering;
use std::fmt;

/// A single SQL value. There is no decimal or date type: numbers are i64/f64
/// and everything textual (including dates) is a string.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Double(f64),
    Str(String),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Double(d) => Some(*d as i64),
            Value::Str(s) => parse_i64(s),
            Value::Null => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Double(d) => Some(*d),
            Value::Str(s) => parse_f64(s),
            Value::Null => None,
        }
    }

    /// MySQL text-protocol representation. `None` means SQL NULL.
    pub fn to_text(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Int(i) => Some(i.to_string()),
            Value::Double(d) => Some(format_double(*d)),
            Value::Str(s) => Some(s.clone()),
        }
    }

    /// WHERE-clause truthiness: NULL and numeric zero are false.
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Int(i) => *i != 0,
            Value::Double(d) => *d != 0.0,
            Value::Str(s) => match parse_f64(s) {
                Some(n) => n != 0.0,
                None => false,
            },
        }
    }
}

/// Print doubles without a trailing `.0` for integral values, like MySQL does.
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
    VarChar(u32),
    Text,
}

impl DataType {
    /// MySQL column type code.
    pub fn mysql_type(&self) -> u8 {
        match self {
            DataType::Int => crate::protocol::MYSQL_TYPE_LONG,
            DataType::BigInt => crate::protocol::MYSQL_TYPE_LONGLONG,
            DataType::Double => crate::protocol::MYSQL_TYPE_DOUBLE,
            DataType::VarChar(_) => crate::protocol::MYSQL_TYPE_VAR_STRING,
            DataType::Text => crate::protocol::MYSQL_TYPE_BLOB,
        }
    }

    pub fn column_length(&self) -> u32 {
        match self {
            DataType::Int => 11,
            DataType::BigInt => 20,
            DataType::Double => 22,
            DataType::VarChar(n) => (*n).max(1),
            DataType::Text => 65535,
        }
    }

    pub fn decimals(&self) -> u8 {
        match self {
            DataType::Double => 31,
            _ => 0,
        }
    }

    pub fn sql_name(&self) -> String {
        match self {
            DataType::Int => "int".to_string(),
            DataType::BigInt => "bigint".to_string(),
            DataType::Double => "double".to_string(),
            DataType::VarChar(n) => format!("varchar({})", n),
            DataType::Text => "text".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    pub nullable: bool,
    pub auto_increment: bool,
    pub primary_key: bool,
    pub default: Option<Value>,
}

impl Column {
    pub fn new(name: &str, ty: DataType) -> Column {
        Column {
            name: name.to_string(),
            ty,
            nullable: true,
            auto_increment: false,
            primary_key: false,
            default: None,
        }
    }

    pub fn with_flags(name: &str, ty: DataType, nullable: bool, auto_increment: bool) -> Column {
        Column {
            name: name.to_string(),
            ty,
            nullable,
            auto_increment,
            primary_key: false,
            default: None,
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

pub type SqlResult<T> = Result<T, MysqlError>;

/// Numeric-or-text comparison, mirroring MySQL's loose coercion rules.
pub fn cmp_values(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Double(x), Value::Double(y)) => x.partial_cmp(y),
        (Value::Int(x), Value::Double(y)) => (*x as f64).partial_cmp(y),
        (Value::Double(x), Value::Int(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Str(x), Value::Str(y)) => match (parse_f64(x), parse_f64(y)) {
            (Some(nx), Some(ny)) if looks_numeric(x) && looks_numeric(y) => nx.partial_cmp(&ny),
            _ => Some(x.cmp(y)),
        },
        (Value::Str(s), other) => {
            if looks_numeric(s) {
                parse_f64(s).and_then(|n| n.partial_cmp(&other.as_f64()?))
            } else {
                Some(s.as_str().cmp(other.to_text().unwrap_or_default().as_str()))
            }
        }
        (other, Value::Str(s)) => {
            if looks_numeric(s) {
                other.as_f64().and_then(|n| n.partial_cmp(&parse_f64(s)?))
            } else {
                Some(other.to_text().unwrap_or_default().as_str().cmp(s.as_str()))
            }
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
