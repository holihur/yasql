//! Recursive-descent parser for the supported SQL subset.

use crate::ast::*;
use crate::lexer::{tokenize, Tok};
use yasql_core::types::{Column, DataType, FkAction, ForeignKey, IsolationLevel, MysqlError, SqlResult, Value};

pub fn parse(sql: &str) -> SqlResult<Stmt> {
    parse_with_params(sql).map(|(stmt, _)| stmt)
}

/// Parse a single SQL expression (used for expression-valued ORDER BY keys).
pub fn parse_expr_sql(sql: &str) -> SqlResult<Expr> {
    parse_expr_sql_at(sql, 0)
}

/// Parse a single SQL expression whose first `?` carries global placeholder
/// index `params_start` (ORDER BY expressions keep their original position in
/// the statement's placeholder sequence).
pub fn parse_expr_sql_at(sql: &str, params_start: u32) -> SqlResult<Expr> {
    let toks = tokenize(sql);
    let mut p = Parser {
        toks,
        pos: 0,
        params: params_start,
        routine_mode: false,
    };
    let e = p.parse_expr()?;
    if !p.at_end() {
        return Err(p.syntax_near("end of expression"));
    }
    Ok(e)
}

/// Split an encoded ORDER BY expression name (`__expr:...` or
/// `__expr:@<base>:...`) into its placeholder base index and expression text.
pub fn order_expr_parts(name: &str) -> Option<(u32, &str)> {
    let rest = name.strip_prefix("__expr:")?;
    if let Some(after_at) = rest.strip_prefix('@') {
        if let Some((digits, tail)) = after_at.split_once(':') {
            if let Ok(base) = digits.parse::<u32>() {
                return Some((base, tail));
            }
        }
    }
    Some((0, rest))
}

/// Parse an encoded ORDER BY expression name preserving placeholder indices.
pub fn parse_order_expr_sql(name: &str) -> SqlResult<Expr> {
    let (base, sql) = order_expr_parts(name).ok_or_else(|| {
        MysqlError::new(1064, "42000", "invalid ORDER BY expression".to_string())
    })?;
    parse_expr_sql_at(sql, base)
}

/// Parse a statement that may contain `?` placeholders; returns the statement
/// and the number of placeholders found (in order of appearance).
pub fn parse_with_params(sql: &str) -> SqlResult<(Stmt, u32)> {
    let trimmed = sql.trim();
    if let Some(rest) = trimmed.strip_prefix("/*M!") {
        if let Some(inner) = rest.strip_suffix("*/") {
            let inner = inner.trim_start_matches(|c: char| c.is_ascii_digit()).trim();
            if !inner.is_empty() {
                if let Ok(parsed) = parse_with_params(inner) {
                    return Ok(parsed);
                }
            }
        }
    }
    let toks = tokenize(sql);
    let mut p = Parser {
        toks,
        pos: 0,
        params: 0,
        routine_mode: false,
    };
    // A query made only of comments/semicolons is a no-op (mysqldump sends
    // versioned-comment probes such as `/*M!...*/` and expects OK).
    p.skip_semis();
    if p.at_end() {
        return Ok((
            Stmt::Noop {
                kind: "empty".to_string(),
            },
            0,
        ));
    }
    let stmt = p.parse_stmt()?;
    p.skip_semis();
    if !p.at_end() {
        let hint = p.rest_hint();
        return Err(MysqlError::syntax(format!(
            "You have an error in your SQL syntax near '{}'",
            hint
        )));
    }
    Ok((stmt, p.params))
}

#[derive(Default)]
struct ParsedLimit {
    limit: Option<u64>,
    offset: u64,
    limit_param: Option<u32>,
    offset_param: Option<u32>,
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    /// Number of `?` placeholders seen so far.
    params: u32,
    routine_mode: bool,
}

/// Render a token slice back into re-parseable SQL text (used to persist
/// view queries and routine/trigger bodies).
pub fn render_tokens(toks: &[Tok]) -> String {
    let mut out = String::new();
    for (i, t) in toks.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match t {
            Tok::Word(w) => out.push_str(w),
            Tok::QuotedIdent(q) => {
                out.push('`');
                for c in q.chars() {
                    if c == '`' {
                        out.push('`');
                    }
                    out.push(c);
                }
                out.push('`');
            }
            Tok::Str(v) => {
                out.push('\'');
                for c in v.chars() {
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
            }
            Tok::Num(n) => out.push_str(n),
            Tok::Sym(s) => out.push_str(s),
            Tok::Placeholder => out.push('?'),
        }
    }
    out
}

fn trim_trailing_semis(toks: &[Tok]) -> &[Tok] {
    let mut end = toks.len();
    while end > 0 && matches!(&toks[end - 1], Tok::Sym(s) if s == ";") {
        end -= 1;
    }
    &toks[..end]
}

/// Parse a routine body (compound BEGIN..END, IF, WHILE or a single statement).
pub fn parse_routine_body(sql: &str) -> SqlResult<Vec<Stmt>> {
    parse_compound_tokens(tokenize(sql))
}

/// Trigger body: one statement or a compound block; statements are returned in order.
pub fn parse_trigger_body(sql: &str) -> SqlResult<Vec<Stmt>> {
    parse_compound_tokens(tokenize(sql))
}

fn parse_compound_tokens(toks: Vec<Tok>) -> SqlResult<Vec<Stmt>> {
    let mut p = Parser {
        toks,
        pos: 0,
        params: 0,
        routine_mode: true,
    };
    let mut out = Vec::new();
    loop {
        p.skip_semis();
        if p.at_end() {
            break;
        }
        out.push(p.parse_stmt()?);
    }
    Ok(out)
}

/// Parse a single SQL data type (used for routine RETURNS types).
pub fn parse_type_sql(sql: &str) -> SqlResult<DataType> {
    let toks = tokenize(sql);
    let mut p = Parser {
        toks,
        pos: 0,
        params: 0,
        routine_mode: false,
    };
    p.skip_semis();
    p.parse_data_type()
}

/// Parse a `params_sql` string into routine parameters.
pub fn parse_routine_params(sql: &str) -> SqlResult<Vec<RoutineParam>> {
    let toks = tokenize(sql);
    let mut p = Parser {
        toks,
        pos: 0,
        params: 0,
        routine_mode: false,
    };
    let mut out = Vec::new();
    p.skip_semis();
    if p.at_end() {
        return Ok(out);
    }
    loop {
        let mode = if p.eat_word("INOUT") {
            "INOUT".to_string()
        } else if p.eat_word("OUT") {
            "OUT".to_string()
        } else {
            p.eat_word("IN");
            "IN".to_string()
        };
        let name = p.ident()?;
        let ty = p.parse_data_type()?;
        out.push(RoutineParam { mode, name, ty });
        if p.eat_sym(",") {
            continue;
        }
        break;
    }
    Ok(out)
}

const CLAUSE_WORDS: &[&str] = &[
    "FROM", "WHERE", "ORDER", "LIMIT", "GROUP", "HAVING", "UNION", "AS", "AND", "OR", "OFFSET",
    "INTO", "VALUES", "SET", "JOIN", "ON", "USING", "ASC", "DESC", "LEFT", "RIGHT", "INNER",
    "OUTER", "CROSS", "NATURAL", "STRAIGHT_JOIN", "LATERAL", "FULL", "FOR", "LOCK",
    "UNION", "INTERSECT", "EXCEPT", "WINDOW", "OVER", "PARTITION", "ROWS", "RANGE",
];

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn peek_at(&self, n: usize) -> Option<&Tok> {
        self.toks.get(self.pos + n)
    }

    fn advance(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn at_end(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn skip_semis(&mut self) {
        while self.eat_sym(";") {}
    }

    /// Consume the rest of the statement (used for accepted-but-ignored syntax).
    fn drain(&mut self) {
        while !self.at_end() && !self.at_sym(";") {
            self.pos += 1;
        }
    }

    fn is_word(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Word(w)) if w.eq_ignore_ascii_case(kw))
    }

    fn is_any_word(&self, kws: &[&str]) -> bool {
        kws.iter().any(|k| self.is_word(k))
    }

    fn at_sym(&self, s: &str) -> bool {
        matches!(self.peek(), Some(Tok::Sym(x)) if x == s)
    }

    fn eat_word(&mut self, kw: &str) -> bool {
        if self.is_word(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_any_word(&mut self, kws: &[&str]) -> bool {
        for k in kws {
            if self.eat_word(k) {
                return true;
            }
        }
        false
    }

    fn eat_sym(&mut self, s: &str) -> bool {
        if self.at_sym(s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, kw: &str) -> SqlResult<()> {
        if self.eat_word(kw) {
            Ok(())
        } else {
            Err(self.syntax_near(kw))
        }
    }

    fn expect_sym(&mut self, s: &str) -> SqlResult<()> {
        if self.eat_sym(s) {
            Ok(())
        } else {
            Err(self.syntax_near(s))
        }
    }

    fn syntax_near(&self, what: &str) -> MysqlError {
        MysqlError::syntax(format!(
            "You have an error in your SQL syntax; expected {} near '{}'",
            what,
            self.rest_hint()
        ))
    }

    fn rest_hint(&self) -> String {
        let mut out = String::new();
        for t in self.toks.iter().skip(self.pos).take(8) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&tok_text(t));
        }
        if self.pos + 8 < self.toks.len() {
            out.push_str(" ...");
        }
        if out.is_empty() {
            out.push_str("<end of statement>");
        }
        out
    }

    /// Identifier, optionally qualified (`db.tbl`, `tbl.col`); returns the last
    /// segment. Quotes are stripped.
    fn option_name(&mut self) -> SqlResult<String> {
        match self.advance() {
            Some(Tok::Word(w)) => Ok(w),
            Some(Tok::QuotedIdent(q)) => Ok(q),
            Some(Tok::Str(s)) => Ok(s),
            _ => Err(self.syntax_near("a name")),
        }
    }

    fn ident(&mut self) -> SqlResult<String> {
        let mut name = match self.advance() {
            Some(Tok::Word(w)) => w,
            Some(Tok::QuotedIdent(q)) => q,
            _ => return Err(self.syntax_near("an identifier")),
        };
        while self.at_sym(".") {
            // `a.b` -> take the last part, but do not consume `.` before `*`
            if matches!(self.peek_at(1), Some(Tok::Sym(s)) if s == "*") {
                break;
            }
            self.advance();
            name = match self.advance() {
                Some(Tok::Word(w)) => w,
                Some(Tok::QuotedIdent(q)) => q,
                _ => return Err(self.syntax_near("an identifier")),
            };
        }
        Ok(name)
    }

    fn parse_u64(&mut self) -> SqlResult<u64> {
        match self.advance() {
            Some(Tok::Num(n)) => n
                .parse::<u64>()
                .map_err(|_| self.syntax_near("an unsigned integer")),
            _ => Err(self.syntax_near("an unsigned integer")),
        }
    }

    fn parse_string_literal(&mut self) -> SqlResult<String> {
        match self.advance() {
            Some(Tok::Str(s)) => Ok(s),
            _ => Err(self.syntax_near("a string literal")),
        }
    }

    // -- statements --------------------------------------------------------

}

fn declared_type_len(type_name: &str) -> Option<u32> {
    let l = type_name.to_ascii_lowercase();
    for p in ["varchar(", "char(", "varbinary(", "binary("] {
        if let Some(rest) = l.strip_prefix(p) {
            if let Some(n) = rest.split(')').next().and_then(|x| x.trim().parse::<u32>().ok()) {
                return Some(n);
            }
        }
    }
    None
}

fn validate_prefix(col: &Column, prefix: Option<u32>, primary: bool) -> SqlResult<()> {
    let tn = col.type_name.to_ascii_lowercase();
    let tn_blob_text = tn.contains("blob")
        || tn.contains("text")
        || tn.starts_with("json")
        || tn.starts_with("geometry");
    let is_blob_text = if tn.is_empty() {
        matches!(col.ty, DataType::Blob | DataType::Text)
    } else {
        tn_blob_text
    };
    let is_string = matches!(col.ty, DataType::VarChar(_) | DataType::Blob | DataType::Text)
        || tn.contains("char")
        || tn.contains("binary")
        || tn.starts_with("enum")
        || tn.starts_with("set");
    match prefix {
        None => {
            if is_blob_text && (primary || true) {
                // Inline secondary BLOB/TEXT indexes without a prefix are
                // diagnosed by the executor; here only catch primary/unique.
                if primary {
                    return Err(MysqlError::new(
                        1170,
                        "42000",
                        format!("BLOB/TEXT column '{}' used in key specification without a key length", col.name),
                    ));
                }
            }
            Ok(())
        }
        Some(p) => {
            if p == 0 {
                return Err(MysqlError::new(1071, "42000", "Specified key was too long; max key length is 0 bytes"));
            }
            if is_blob_text {
                let limit = if col.type_name.to_ascii_lowercase().contains("text") { 768 } else { 3072 };
                if p > limit {
                    return Err(MysqlError::new(
                        1071,
                        "42000",
                        format!("Specified key was too long; max key length is {} bytes", limit),
                    ));
                }
            }
            if !is_string || primary {
                return Err(MysqlError::new(
                    1089,
                    "HY000",
                    "Incorrect prefix key; the used key part isn't a string, the used length is longer than the key part, or the storage engine doesn't support unique prefix keys",
                ));
            }
            if !is_blob_text {
                if let Some(maxlen) = declared_type_len(&col.type_name) {
                    if p > maxlen {
                        return Err(MysqlError::new(
                            1089,
                            "HY000",
                            "Incorrect prefix key; the used key part isn't a string, the used length is longer than the key part, or the storage engine doesn't support unique prefix keys",
                        ));
                    }
                }
            }
            Ok(())
        }
    }
}

fn split_table_name(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, t)) => t.to_string(),
        None => name.to_string(),
    }
}

fn tok_is_word(t: &Tok, kw: &str) -> bool {
    matches!(t, Tok::Word(w) if w.eq_ignore_ascii_case(kw))
}

/// Reserved words may not be used as bare identifiers/expressions.
fn is_reserved_word(w: &str) -> bool {
    const RESERVED: &[&str] = &[
        "FROM", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "UNION", "JOIN",
        "INNER", "LEFT", "RIGHT", "CROSS", "ON", "USING", "AS", "AND", "OR", "NOT", "XOR",
        "IS", "LIKE", "IN", "BETWEEN", "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE",
        "DROP", "ALTER", "TABLE", "VALUES", "INTO", "SET", "SHOW", "USE", "DESCRIBE",
        "ASC", "DESC", "DISTINCT", "FOR",
    ];
    RESERVED.iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// Decode a hex string into raw bytes (odd length is left-padded with 0).
pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 == 1 {
        let mut padded = String::with_capacity(s.len() + 1);
        padded.push('0');
        padded.push_str(s);
        return decode_hex(&padded);
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

fn number_value(n: &str) -> Value {
    if n.contains('.') && !n.contains('e') && !n.contains('E') {
        let frac = n.split_once('.').map(|(_, f)| f.len()).unwrap_or(0);
        if frac <= 38 {
            if let Some(d) = yasql_core::types::parse_decimal(&Value::Str(n.to_string()), frac as u8) {
                return Value::Decimal(d, frac as u8);
            }
        }
    }
    if n.contains('.') || n.contains('e') || n.contains('E') {
        match n.parse::<f64>() {
            Ok(d) => Value::Double(d),
            Err(_) => Value::Str(n.to_string()),
        }
    } else {
        match n.parse::<i64>() {
            Ok(i) => Value::Int(i),
            Err(_) => {
                if let Some(d) = yasql_core::types::parse_decimal(&Value::Str(n.to_string()), 0) {
                    Value::Decimal(d, 0)
                } else {
                    match n.parse::<f64>() {
                        Ok(d) => Value::Double(d),
                        Err(_) => Value::Str(n.to_string()),
                    }
                }
            }
        }
    }
}

pub fn tok_text(t: &Tok) -> String {
    match t {
        Tok::Word(w) => w.clone(),
        Tok::QuotedIdent(q) => format!("`{}`", q),
        Tok::Str(s) => format!("'{}'", s.replace('\'', "''")),
        Tok::Num(n) => n.clone(),
        Tok::Sym(s) => s.clone(),
        Tok::Placeholder => "?".to_string(),
    }
}


mod stmt;
mod ddl;
mod types;
mod query;
mod admin;
mod expr;

#[cfg(test)]
mod tests;
