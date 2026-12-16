//! Recursive-descent parser for the supported SQL subset.

use crate::sql::ast::*;
use crate::sql::lexer::{tokenize, Tok};
use crate::types::{Column, DataType, FkAction, ForeignKey, IsolationLevel, MysqlError, SqlResult, Value};

pub fn parse(sql: &str) -> SqlResult<Stmt> {
    parse_with_params(sql).map(|(stmt, _)| stmt)
}

/// Parse a single SQL expression (used for expression-valued ORDER BY keys).
pub fn parse_expr_sql(sql: &str) -> SqlResult<Expr> {
    let toks = tokenize(sql);
    let mut p = Parser {
        toks,
        pos: 0,
        params: 0,
        routine_mode: false,
    };
    let e = p.parse_expr()?;
    if !p.at_end() {
        return Err(p.syntax_near("end of expression"));
    }
    Ok(e)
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

    fn parse_stmt(&mut self) -> SqlResult<Stmt> {
        // Routine loop/block labels: `lbl: WHILE ...` / `lbl: BEGIN ... END`
        if let (Some(Tok::Word(lbl)), Some(Tok::Sym(colon))) =
            (self.peek().cloned(), self.peek_at(1).cloned())
        {
            if colon == ":" && !is_reserved_word(&lbl) {
                self.pos += 2;
                let mut stmt = self.parse_stmt()?;
                match &mut stmt {
                    Stmt::While { label, .. } | Stmt::Block { label, .. } => {
                        *label = Some(lbl.to_ascii_lowercase());
                    }
                    _ => {}
                }
                return Ok(stmt);
            }
        }
        let kw = match self.peek() {
            Some(Tok::Word(w)) => w.to_ascii_uppercase(),
            Some(Tok::Sym(s)) if s == "(" => {
                let sel = self.parse_select()?;
                return Ok(Stmt::Select(sel));
            }
            _ => return Err(self.syntax_near("a SQL statement")),
        };

        match kw.as_str() {
            "CREATE" => {
                self.advance();
                self.parse_create()
            }
            "DROP" => {
                self.advance();
                self.parse_drop()
            }
            "TRUNCATE" => {
                self.advance();
                self.eat_word("TABLE");
                Ok(Stmt::Truncate {
                    name: self.parse_column_name()?,
                })
            }
            "INSERT" | "REPLACE" => {
                self.advance();
                self.parse_insert()
            }
            "SELECT" | "WITH" | "VALUES" => {
                let sel = self.parse_select()?;
                Ok(Stmt::Select(sel))
            }
            "UPDATE" => {
                self.advance();
                self.parse_update()
            }
            "DELETE" => {
                self.advance();
                self.parse_delete()
            }
            "SHOW" => {
                self.advance();
                self.parse_show()
            }
            "DESCRIBE" | "DESC" | "EXPLAIN" => {
                self.advance();
                Ok(Stmt::Describe {
                    name: self.parse_column_name()?,
                    full: false,
                    db: None,
                    like: None,
                    filter: None,
                })
            }
            "USE" => {
                self.advance();
                Ok(Stmt::Use { db: self.ident()? })
            }
            "GRANT" => {
                self.advance();
                self.parse_grant(true)
            }
            "REVOKE" => {
                self.advance();
                self.parse_grant(false)
            }
            "START" => {
                self.drain();
                Ok(Stmt::Begin)
            }
            "BEGIN" => {
                self.advance();
                if self.routine_mode {
                    let stmts = self.parse_stmt_list_until(&["END"])?;
                    self.expect_word("END")?;
                    Ok(Stmt::Block { label: None, stmts })
                } else {
                    self.drain();
                    Ok(Stmt::Begin)
                }
            }
            "DECLARE" => {
                self.advance();
                let mut names = Vec::new();
                loop {
                    names.push(self.ident()?);
                    if self.eat_sym(",") {
                        continue;
                    }
                    break;
                }
                let ty = self.parse_data_type()?;
                let default = if self.eat_word("DEFAULT") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                let vars = names
                    .into_iter()
                    .map(|n| (n, ty, default.clone()))
                    .collect();
                Ok(Stmt::Declare { vars })
            }
            "IF" => {
                self.advance();
                let mut branches = Vec::new();
                let cond = self.parse_expr()?;
                self.expect_word("THEN")?;
                let body = self.parse_stmt_list_until(&["ELSEIF", "ELSE", "END"])?;
                branches.push((cond, body));
                while self.eat_word("ELSEIF") {
                    let cond = self.parse_expr()?;
                    self.expect_word("THEN")?;
                    let body = self.parse_stmt_list_until(&["ELSEIF", "ELSE", "END"])?;
                    branches.push((cond, body));
                }
                let else_branch = if self.eat_word("ELSE") {
                    self.parse_stmt_list_until(&["END"])?
                } else {
                    Vec::new()
                };
                self.expect_word("END")?;
                self.expect_word("IF")?;
                Ok(Stmt::If {
                    branches,
                    else_branch,
                })
            }
            "WHILE" => {
                self.advance();
                let cond = self.parse_expr()?;
                self.expect_word("DO")?;
                let body = self.parse_stmt_list_until(&["END"])?;
                self.expect_word("END")?;
                self.expect_word("WHILE")?;
                Ok(Stmt::While {
                    label: None,
                    cond,
                    body,
                })
            }
            "LEAVE" => {
                self.advance();
                Ok(Stmt::Leave(self.ident()?))
            }
            "ITERATE" => {
                self.advance();
                Ok(Stmt::Iterate(self.ident()?))
            }
            "RETURN" => {
                self.advance();
                Ok(Stmt::Return(self.parse_expr()?))
            }
            "PREPARE" => {
                self.advance();
                let name = self.ident()?.to_ascii_lowercase();
                self.expect_word("FROM")?;
                let source = if let Some(Tok::Word(w)) = self.peek().cloned() {
                    if w.starts_with('@') && !w.starts_with("@@") {
                        self.advance();
                        Expr::UserVar(w.trim_start_matches('@').to_ascii_lowercase())
                    } else {
                        self.parse_expr()?
                    }
                } else {
                    self.parse_expr()?
                };
                self.drain();
                Ok(Stmt::PrepareSql { name, source })
            }
            "EXECUTE" => {
                self.advance();
                let name = self.ident()?.to_ascii_lowercase();
                let mut using = Vec::new();
                if self.eat_word("USING") {
                    loop {
                        using.push(self.parse_expr()?);
                        if self.eat_sym(",") {
                            continue;
                        }
                        break;
                    }
                }
                self.drain();
                Ok(Stmt::ExecuteSql { name, using })
            }
            "DEALLOCATE" => {
                self.advance();
                self.eat_word("PREPARE");
                let name = self.ident()?.to_ascii_lowercase();
                self.drain();
                Ok(Stmt::DeallocatePrepare { name })
            }
            "CALL" => {
                self.advance();
                let name = self.parse_column_name()?;
                let mut args = Vec::new();
                if self.at_sym("(") {
                    self.advance();
                    if !self.at_sym(")") {
                        loop {
                            args.push(self.parse_expr()?);
                            if self.eat_sym(",") {
                                continue;
                            }
                            break;
                        }
                    }
                    self.expect_sym(")")?;
                }
                Ok(Stmt::Call { name, args })
            }
            "COMMIT" | "ROLLBACK" => {
                self.drain();
                if kw == "COMMIT" {
                    Ok(Stmt::Commit)
                } else {
                    Ok(Stmt::Rollback)
                }
            }
            "SET" => {
                self.advance();
                self.parse_set()
            }
            "ANALYZE" | "CHECK" | "OPTIMIZE" | "REPAIR" => {
                self.advance();
                self.eat_any_word(&["NO_WRITE_TO_BINLOG", "LOCAL"]);
                self.eat_word("TABLE");
                let mut tables = Vec::new();
                loop {
                    tables.push(self.ident()?);
                    if self.eat_sym(",") {
                        continue;
                    }
                    break;
                }
                if kw == "ANALYZE" {
                    while !self.at_end() && !self.at_sym(";") {
                        if self.eat_word("USING") {
                            if self.eat_word("DATA") {
                                if let Some(Tok::Str(txt)) = self.peek().cloned() {
                                    self.advance();
                                    if serde_json::from_str::<serde_json::Value>(&txt).is_err() {
                                        return Err(MysqlError::new(
                                            1064,
                                            "42000",
                                            "Failed to parse histogram statistics data",
                                        ));
                                    }
                                    continue;
                                }
                            }
                        } else {
                            self.advance();
                        }
                    }
                }
                self.drain();
                Ok(Stmt::TableMaintenance {
                    op: kw.to_ascii_lowercase(),
                    tables,
                })
            }
            "ALTER" => {
                self.advance();
                self.parse_alter()
            }
            "FLUSH" | "SAVEPOINT" | "RELEASE" | "LOCK" | "UNLOCK" | "DO"
            | "CHECKSUM" | "RESET" | "XA" | "KILL"
            | "RENAME" => {
                self.drain();
                Ok(Stmt::Noop {
                    kind: kw.to_string(),
                })
            }
            _ => Err(self.syntax_near("a supported SQL statement")),
        }
    }

    fn parse_stmt_list_until(&mut self, stops: &[&str]) -> SqlResult<Vec<Stmt>> {
        let mut out = Vec::new();
        loop {
            self.skip_semis();
            if self.at_end() {
                break;
            }
            if stops.iter().any(|k| self.is_word(k)) {
                break;
            }
            out.push(self.parse_stmt()?);
        }
        Ok(out)
    }

    fn parse_account_name(&mut self) -> SqlResult<(String, String)> {
        let name = match self.advance() {
            Some(Tok::Word(w)) => w,
            Some(Tok::Str(s)) => s,
            Some(Tok::QuotedIdent(s)) => s,
            _ => return Err(self.syntax_near("user name")),
        };
        if let Some((u, h)) = name.split_once('@') {
            if !u.is_empty() && !h.is_empty() {
                return Ok((u.to_string(), h.to_string()));
            }
        }
        let host = if self.eat_word("@") || self.eat_sym("@") {
            match self.advance() {
                Some(Tok::Word(w)) => w,
                Some(Tok::Str(s)) => s,
                Some(Tok::QuotedIdent(s)) => s,
                _ => return Err(self.syntax_near("host name")),
            }
        } else if let Some(Tok::Word(w)) = self.peek().cloned() {
            if let Some(h) = w.strip_prefix('@') {
                if !h.is_empty() {
                    self.advance();
                    h.to_string()
                } else {
                    "%".to_string()
                }
            } else {
                "%".to_string()
            }
        } else {
            "%".to_string()
        };
        Ok((name, host))
    }

    fn parse_create_user(&mut self) -> SqlResult<Stmt> {
        let if_not_exists = if self.eat_word("IF") {
            self.expect_word("NOT")?;
            self.expect_word("EXISTS")?;
            true
        } else {
            false
        };
        let (name, host) = self.parse_account_name()?;
        let mut password = String::new();
        if self.eat_word("IDENTIFIED") {
            if self.eat_word("WITH") {
                self.advance();
            }
            if self.eat_word("BY") {
                self.eat_word("PASSWORD");
                password = match self.advance() {
                    Some(Tok::Str(s)) => s,
                    Some(Tok::Word(w)) => w,
                    Some(Tok::QuotedIdent(s)) => s,
                    _ => return Err(self.syntax_near("password")),
                };
            }
        }
        self.drain();
        Ok(Stmt::CreateUser {
            name,
            host,
            password,
            if_not_exists,
        })
    }

    fn parse_grant(&mut self, is_grant: bool) -> SqlResult<Stmt> {
        let mut privileges = Vec::new();
        loop {
            if self.eat_word("ALL") {
                self.eat_word("PRIVILEGES");
                privileges.push("ALL".to_string());
            } else if self.eat_word("GRANT") {
                self.expect_word("OPTION")?;
                privileges.push("GRANT OPTION".to_string());
            } else {
                let first = match self.advance() {
                    Some(Tok::Word(w)) => w.to_ascii_uppercase(),
                    Some(Tok::QuotedIdent(w)) => w.to_ascii_uppercase(),
                    _ => return Err(self.syntax_near("privilege")),
                };
                let mut p = first;
                if matches!(p.as_str(), "CREATE" | "SHOW" | "ALTER" | "DROP")
                    && self.is_any_word(&["VIEW", "USER", "ROUTINE", "TRIGGER", "EVENT"])
                {
                    if let Some(Tok::Word(w)) = self.advance() {
                        p = format!("{} {}", p, w.to_ascii_uppercase());
                    }
                } else if p == "LOCK" && self.eat_word("TABLES") {
                    p = "LOCK TABLES".to_string();
                } else if p == "CREATE" && self.eat_word("TEMPORARY") {
                    self.eat_word("TABLES");
                    p = "CREATE TEMPORARY TABLES".to_string();
                }
                privileges.push(p);
            }
            if self.eat_sym(",") {
                continue;
            }
            break;
        }
        self.expect_word("ON")?;
        self.eat_any_word(&["TABLE", "FUNCTION", "PROCEDURE", "GLOBAL", "SESSION"]);
        let (db, table) = if self.eat_sym("*") {
            self.expect_sym(".")?;
            self.expect_sym("*")?;
            (None, None)
        } else {
            let first = match self.advance() {
                Some(Tok::Word(w)) => w,
                Some(Tok::QuotedIdent(q)) => q,
                _ => return Err(self.syntax_near("database name")),
            };
            if self.eat_sym(".") {
                if self.eat_sym("*") {
                    (Some(first), None)
                } else {
                    let second = match self.advance() {
                        Some(Tok::Word(w)) => w,
                        Some(Tok::QuotedIdent(q)) => q,
                        _ => return Err(self.syntax_near("table name")),
                    };
                    (Some(first), Some(second))
                }
            } else {
                (Some(first), None)
            }
        };
        if is_grant {
            self.expect_word("TO")?;
        } else {
            self.expect_word("FROM")?;
        }
        let (user, host) = self.parse_account_name()?;
        let mut identified_by = None;
        if is_grant && self.eat_word("IDENTIFIED") {
            if self.eat_word("WITH") {
                self.advance();
            }
            self.expect_word("BY")?;
            let pw = match self.advance() {
                Some(Tok::Str(s)) => s,
                Some(Tok::Word(w)) => w,
                Some(Tok::QuotedIdent(s)) => s,
                _ => return Err(self.syntax_near("password")),
            };
            identified_by = Some(pw);
        }
        let mut grant_option = false;
        if is_grant && self.eat_word("WITH") {
            self.expect_word("GRANT")?;
            self.expect_word("OPTION")?;
            grant_option = true;
        }
        self.drain();
        if is_grant {
            Ok(Stmt::Grant {
                privileges,
                db,
                table,
                user,
                host,
                grant_option,
                identified_by,
            })
        } else {
            Ok(Stmt::Revoke {
                privileges,
                db,
                table,
                user,
                host,
            })
        }
    }

    fn parse_create(&mut self) -> SqlResult<Stmt> {
        let mut or_replace = false;
        if self.eat_word("OR") {
            self.expect_word("REPLACE")?;
            or_replace = true;
        }
        // Skip CREATE VIEW preamble options (ALGORITHM=.../DEFINER=.../SQL SECURITY ...)
        loop {
            if self.is_any_word(&[
                "TABLE", "DATABASE", "SCHEMA", "INDEX", "UNIQUE", "VIEW", "TRIGGER", "PROCEDURE",
                "FUNCTION", "USER",
            ]) {
                break;
            }
            if self.eat_word("ALGORITHM") {
                self.eat_sym("=");
                self.advance();
                continue;
            }
            if self.eat_word("DEFINER") {
                self.eat_sym("=");
                self.advance();
                if self.eat_sym("@") {
                    self.advance();
                }
                continue;
            }
            if self.eat_word("SQL") {
                self.eat_word("SECURITY");
                self.advance();
                continue;
            }
            if self.at_end() || self.at_sym(";") {
                break;
            }
            // Unknown preamble token: consume to avoid a stall.
            self.advance();
        }
        if self.eat_word("USER") {
            return self.parse_create_user();
        }
        if self.eat_word("VIEW") {
            return self.parse_create_view(or_replace);
        }
        if self.eat_word("TRIGGER") {
            return self.parse_create_trigger();
        }
        if self.eat_word("PROCEDURE") {
            return self.parse_create_routine("PROCEDURE");
        }
        if self.eat_word("FUNCTION") {
            return self.parse_create_routine("FUNCTION");
        }
        if or_replace {
            return Err(self.syntax_near("VIEW"));
        }
        if self.eat_word("TABLE") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_column_name()?;
            if self.eat_word("LIKE") {
                let like = self.parse_column_name()?;
                self.drain();
                return Ok(Stmt::CreateTableLike {
                    name,
                    if_not_exists,
                    like,
                });
            }
            if self.eat_word("AS") || self.is_word("SELECT") {
                let query = if self.at_sym("(") {
                    self.advance();
                    let q = self.parse_select()?;
                    self.expect_sym(")")?;
                    q
                } else {
                    self.parse_select()?
                };
                return Ok(Stmt::CreateTableAs {
                    name,
                    if_not_exists,
                    query: Box::new(query),
                });
            }
            self.expect_sym("(")?;
            let mut columns: Vec<Column> = Vec::new();
            let mut uniques: Vec<Vec<String>> = Vec::new();
            let mut indexes: Vec<InlineIndexDef> = Vec::new();
            let mut foreign_keys: Vec<ForeignKey> = Vec::new();
            loop {
                if self.eat_sym(")") {
                    break;
                }
                if self.is_any_word(&[
                    "PRIMARY",
                    "UNIQUE",
                    "KEY",
                    "INDEX",
                    "CONSTRAINT",
                    "FOREIGN",
                    "FULLTEXT",
                    "SPATIAL",
                    "CHECK",
                ]) {
                    if let Some(group) =
                        self.parse_table_constraint(&mut columns, &mut foreign_keys, &mut indexes)?
                    {
                        uniques.push(group);
                    }
                } else {
                    let (col, inline_fk) = self.parse_column_def()?;
                    columns.push(col);
                    if let Some(fk) = inline_fk {
                        foreign_keys.push(fk);
                    }
                }
                if self.eat_sym(",") {
                    continue;
                }
                self.expect_sym(")")?;
                break;
            }
            // table options (ENGINE=..., DEFAULT CHARSET=..., COMMENT=...)
            let mut comment = String::new();
            while !self.at_end() && !self.at_sym(";") {
                if self.eat_word("COMMENT") {
                    let _ = self.eat_sym("=");
                    if let Some(Tok::Str(c)) = self.peek().cloned() {
                        self.advance();
                        comment = c;
                        continue;
                    }
                    comment = self.parse_string_literal()?;
                } else {
                    self.advance();
                }
            }
            if columns.is_empty() {
                return Err(MysqlError::syntax("a table must have at least one column"));
            }
            Ok(Stmt::CreateTable {
                name,
                if_not_exists,
                columns,
                uniques,
                indexes,
                foreign_keys,
                comment,
            })
        } else if self.eat_any_word(&["DATABASE", "SCHEMA"]) {
            let if_not_exists = if self.eat_word("IF") {
                self.expect_word("NOT")?;
                self.expect_word("EXISTS")?;
                true
            } else {
                false
            };
            let db = self.ident()?;
            self.drain();
            Ok(Stmt::CreateDatabase {
                name: db,
                if_not_exists,
            })
        } else if self.is_word("INDEX") || self.is_word("UNIQUE") {
            let unique = self.eat_word("UNIQUE");
            self.expect_word("INDEX")?;
            let name = self.ident()?;
            if self.eat_word("USING") {
                self.advance();
            }
            self.expect_word("ON")?;
            let table = self.parse_column_name()?;
            self.expect_sym("(")?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_column_name()?);
                // Optional index key prefix length, e.g. col(10); accepted and
                // treated as a full-column index (prefix lengths are advisory
                // in yasql's storage layer).
                if self.eat_sym("(") {
                    let _ = self.parse_u64()?;
                    self.expect_sym(")")?;
                }
                if self.eat_word("ASC") || self.eat_word("DESC") {
                    // index direction parsed but stored as ascending key
                }
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.expect_sym(")")?;
            if self.eat_word("USING") {
                self.advance();
            }
            self.drain();
            Ok(Stmt::CreateIndex {
                name,
                table,
                columns,
                unique,
            })
        } else {
            Err(self.syntax_near("TABLE"))
        }
    }

    fn parse_create_view(&mut self, or_replace: bool) -> SqlResult<Stmt> {
        let if_not_exists = if self.is_word("IF") {
            self.advance();
            self.expect_word("NOT")?;
            self.expect_word("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_column_name()?;
        let mut columns = Vec::new();
        if self.at_sym("(") {
            columns = self.parse_ident_list()?;
        }
        self.expect_word("AS")?;
        let start = self.pos;
        let query = self.parse_select()?;
        let end = self.pos;
        let query_sql = render_tokens(&self.toks[start..end]);
        if self.eat_word("WITH") {
            self.eat_any_word(&["CASCADED", "LOCAL"]);
            self.eat_word("CHECK");
            self.eat_word("OPTION");
        }
        if if_not_exists {
            // Handled by executor via a marker in or_replace? Keep a no-op
            // disambiguation: we only support OR REPLACE and plain CREATE; treat
            // IF NOT EXISTS as or_replace=false without special handling.
        }
        Ok(Stmt::CreateView {
            name,
            or_replace,
            columns,
            query,
            query_sql,
        })
    }

    fn parse_create_trigger(&mut self) -> SqlResult<Stmt> {
        let name = self.parse_column_name()?;
        let timing = if self.eat_word("BEFORE") {
            "BEFORE".to_string()
        } else if self.eat_word("AFTER") {
            "AFTER".to_string()
        } else {
            return Err(self.syntax_near("BEFORE or AFTER"));
        };
        let event = if self.eat_word("INSERT") {
            "INSERT".to_string()
        } else if self.eat_word("UPDATE") {
            "UPDATE".to_string()
        } else if self.eat_word("DELETE") {
            "DELETE".to_string()
        } else {
            return Err(self.syntax_near("INSERT, UPDATE or DELETE"));
        };
        self.expect_word("ON")?;
        let table = self.parse_column_name()?;
        self.expect_word("FOR")?;
        self.expect_word("EACH")?;
        self.expect_word("ROW")?;
        let start = self.pos;
        self.pos = self.toks.len();
        let body_sql = render_tokens(trim_trailing_semis(&self.toks[start..]));
        Ok(Stmt::CreateTrigger {
            name,
            table,
            timing,
            event,
            body_sql,
        })
    }

    fn parse_create_routine(&mut self, kind: &str) -> SqlResult<Stmt> {
        let name = self.parse_column_name()?;
        self.expect_sym("(")?;
        let pstart = self.pos;
        let mut depth = 1usize;
        while !self.at_end() {
            if self.at_sym("(") {
                depth += 1;
            } else if self.at_sym(")") {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            self.advance();
        }
        let pend = self.pos;
        self.expect_sym(")")?;
        let params_sql = render_tokens(&self.toks[pstart..pend]);
        let mut returns_sql = None;
        if self.eat_word("RETURNS") {
            let rstart = self.pos;
            let _ty = self.parse_data_type()?;
            returns_sql = Some(render_tokens(&self.toks[rstart..self.pos]));
        }
        // Consume routine characteristics before the body.
        loop {
            if self.eat_word("DETERMINISTIC")
                || self.eat_word("LANGUAGE")
                || self.eat_word("COMMENT")
            {
                if !self.at_end() && !self.at_sym(";") {
                    self.advance();
                }
                continue;
            }
            if self.is_word("NOT") {
                self.advance();
                self.eat_word("DETERMINISTIC");
                continue;
            }
            if self.eat_word("NO") {
                self.eat_word("SQL");
                continue;
            }
            if self.is_word("READS") || self.is_word("MODIFIES") || self.is_word("CONTAINS") {
                self.advance();
                self.eat_word("SQL");
                self.eat_word("DATA");
                continue;
            }
            if self.is_word("SQL") {
                self.advance();
                if self.eat_word("SECURITY") {
                    self.advance();
                }
                continue;
            }
            break;
        }
        let bstart = self.pos;
        self.pos = self.toks.len();
        let body_sql = render_tokens(trim_trailing_semis(&self.toks[bstart..]));
        Ok(Stmt::CreateRoutine {
            name,
            kind: kind.to_string(),
            params_sql,
            returns_sql,
            body_sql,
        })
    }

    fn parse_drop(&mut self) -> SqlResult<Stmt> {
        self.eat_word("TEMPORARY");
        if self.eat_word("TABLE") {
            let if_exists = if self.eat_word("IF") {
                self.expect_word("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = vec![self.parse_column_name()?];
            while self.eat_sym(",") {
                names.push(self.parse_column_name()?);
            }
            Ok(Stmt::DropTable { names, if_exists })
        } else if self.eat_word("VIEW") {
            let if_exists = if self.eat_word("IF") {
                self.expect_word("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = vec![self.parse_column_name()?];
            while self.eat_sym(",") {
                names.push(self.parse_column_name()?);
            }
            Ok(Stmt::DropView { names, if_exists })
        } else if self.eat_word("TRIGGER") {
            let if_exists = if self.eat_word("IF") {
                self.expect_word("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_column_name()?;
            Ok(Stmt::DropTrigger { name, if_exists })
        } else if self.is_word("PROCEDURE") || self.is_word("FUNCTION") {
            let kind = if self.eat_word("PROCEDURE") {
                "PROCEDURE"
            } else {
                self.expect_word("FUNCTION")?;
                "FUNCTION"
            };
            let if_exists = if self.eat_word("IF") {
                self.expect_word("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.parse_column_name()?;
            Ok(Stmt::DropRoutine {
                name,
                kind: kind.to_string(),
                if_exists,
            })
        } else if self.eat_any_word(&["DATABASE", "SCHEMA"]) {
            let if_exists = if self.eat_word("IF") {
                self.expect_word("EXISTS")?;
                true
            } else {
                false
            };
            let db = self.ident()?;
            self.drain();
            Ok(Stmt::DropDatabase {
                name: db,
                if_exists,
            })
        } else if self.eat_word("USER") {
            let if_exists = if self.eat_word("IF") {
                self.expect_word("EXISTS")?;
                true
            } else {
                false
            };
            let mut users = Vec::new();
            loop {
                users.push(self.parse_account_name()?);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
            self.drain();
            Ok(Stmt::DropUser { users, if_exists })
        } else if self.eat_word("INDEX") {
            let name = self.ident()?;
            self.expect_word("ON")?;
            let table = self.parse_column_name()?;
            self.drain();
            Ok(Stmt::DropIndex { name, table })
        } else {
            Err(self.syntax_near("TABLE"))
        }
    }

    /// Parse one table-level constraint. Primary keys are folded into the
    /// columns; unique constraints are returned so the executor can resolve
    /// them to column indices.
    fn parse_fk_action(&mut self) -> SqlResult<FkAction> {
        if self.eat_word("RESTRICT") {
            Ok(FkAction::Restrict)
        } else if self.eat_word("CASCADE") {
            Ok(FkAction::Cascade)
        } else if self.eat_word("NO") {
            self.expect_word("ACTION")?;
            Ok(FkAction::NoAction)
        } else if self.eat_word("SET") {
            if self.eat_word("NULL") {
                Ok(FkAction::SetNull)
            } else if self.eat_word("DEFAULT") {
                Err(MysqlError::new(
                    1235,
                    "42000",
                    "ON DELETE/UPDATE SET DEFAULT is not supported by yasql",
                ))
            } else {
                Err(self.syntax_near("NULL"))
            }
        } else {
            Err(self.syntax_near("RESTRICT, CASCADE, SET NULL or NO ACTION"))
        }
    }

    fn parse_fk_actions(&mut self) -> SqlResult<(FkAction, FkAction)> {
        let mut on_delete = FkAction::Restrict;
        let mut on_update = FkAction::Restrict;
        loop {
            if self.eat_word("MATCH") {
                self.advance();
                continue;
            }
            if self.eat_word("ON") {
                if self.eat_word("DELETE") {
                    on_delete = self.parse_fk_action()?;
                    continue;
                }
                if self.eat_word("UPDATE") {
                    on_update = self.parse_fk_action()?;
                    continue;
                }
                return Err(self.syntax_near("DELETE or UPDATE"));
            }
            break;
        }
        Ok((on_delete, on_update))
    }

    /// `REFERENCES parent [(cols)] [ON DELETE ...] [ON UPDATE ...]`
    fn parse_references_tail(
        &mut self,
        name: String,
        columns: Vec<String>,
    ) -> SqlResult<ForeignKey> {
        let ref_table = self.parse_column_name()?;
        let ref_columns = if self.at_sym("(") {
            self.parse_ident_list()?
        } else {
            Vec::new()
        };
        let (on_delete, on_update) = self.parse_fk_actions()?;
        Ok(ForeignKey {
            name,
            columns,
            ref_table,
            ref_columns,
            on_delete,
            on_update,
        })
    }

    /// `FOREIGN KEY [name] (cols) REFERENCES ...` (FOREIGN already consumed).
    fn parse_fk_constraint_tail(&mut self, name: Option<String>) -> SqlResult<ForeignKey> {
        self.eat_word("KEY");
        if !self.at_sym("(")
            && matches!(self.peek(), Some(Tok::Word(_)) | Some(Tok::QuotedIdent(_)))
        {
            self.ident()?; // optional index name
        }
        let columns = self.parse_ident_list()?;
        self.expect_word("REFERENCES")?;
        self.parse_references_tail(name.unwrap_or_default(), columns)
    }

    fn parse_index_specs(&mut self) -> SqlResult<Vec<(String, Option<u32>)>> {
        self.expect_sym("(")?;
        let mut cols = Vec::new();
        loop {
            let name = self.parse_column_name()?;
            let prefix = if self.eat_sym("(") {
                let n = self.parse_u64()? as u32;
                self.expect_sym(")")?;
                Some(n)
            } else {
                None
            };
            let _ = self.eat_any_word(&["ASC", "DESC"]);
            cols.push((name, prefix));
            if self.eat_sym(",") {
                continue;
            }
            self.expect_sym(")")?;
            break;
        }
        Ok(cols)
    }

    fn parse_table_constraint(
        &mut self,
        columns: &mut Vec<Column>,
        foreign_keys: &mut Vec<ForeignKey>,
        indexes: &mut Vec<InlineIndexDef>,
    ) -> SqlResult<Option<Vec<String>>> {
        if self.eat_word("PRIMARY") {
            self.eat_word("KEY");
            if !self.at_sym("(") && matches!(self.peek(), Some(Tok::Word(_))) {
                self.ident()?; // optional index name, e.g. PRIMARY KEY pk (id)
            }
            let specs = self.parse_index_specs()?;
            for (name, prefix) in &specs {
                let idx = columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| {
                        MysqlError::new(
                            1072,
                            "42000",
                            format!("Key column '{}' doesn't exist in table", name),
                        )
                    })?;
                validate_prefix(&columns[idx], *prefix, true)?;
                columns[idx].primary_key = true;
                columns[idx].nullable = false;
            }
            return Ok(None);
        }

        if self.eat_word("UNIQUE") {
            self.eat_word("KEY");
            self.eat_word("INDEX");
            let mut idx_name = None;
            if !self.at_sym("(")
                && matches!(self.peek(), Some(Tok::Word(_)) | Some(Tok::QuotedIdent(_)))
            {
                idx_name = Some(self.ident()?);
            }
            let specs = self.parse_index_specs()?;
            for (name, prefix) in &specs {
                if let Some(idx) = columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)) {
                    validate_prefix(&columns[idx], *prefix, false)?;
                } else {
                    return Err(MysqlError::new(1072, "42000", format!("Key column '{}' doesn't exist in table", name)));
                }
            }
            let name = idx_name.unwrap_or_else(|| specs.first().map(|(n, _)| n.clone()).unwrap_or_default());
            indexes.push((name, specs, true));
            return Ok(None);
        }

        if self.eat_word("CONSTRAINT") {
            let mut cname: Option<String> = None;
            if matches!(self.peek(), Some(Tok::Word(_)) | Some(Tok::QuotedIdent(_)))
                && !self.is_any_word(&["UNIQUE", "PRIMARY", "FOREIGN", "CHECK"])
            {
                cname = Some(self.ident()?);
            }
            if self.eat_word("UNIQUE") {
                self.eat_word("KEY");
                self.eat_word("INDEX");
                let specs = self.parse_index_specs()?;
                for (name, prefix) in &specs {
                    if let Some(idx) = columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)) {
                        validate_prefix(&columns[idx], *prefix, false)?;
                    } else {
                        return Err(MysqlError::new(1072, "42000", format!("Key column '{}' doesn't exist in table", name)));
                    }
                }
                let name = cname.unwrap_or_else(|| specs.first().map(|(n, _)| n.clone()).unwrap_or_default());
                indexes.push((name, specs, true));
                return Ok(None);
            }
            if self.is_word("PRIMARY") {
                return self.parse_table_constraint(columns, foreign_keys, indexes);
            }
            if self.eat_word("FOREIGN") {
                let fk = self.parse_fk_constraint_tail(cname)?;
                foreign_keys.push(fk);
                return Ok(None);
            }
            self.skip_until_top_level(&[","])?;
            return Ok(None);
        }

        if self.is_word("FOREIGN") {
            self.advance();
            let fk = self.parse_fk_constraint_tail(None)?;
            foreign_keys.push(fk);
            return Ok(None);
        }

        if self.eat_word("KEY") || self.eat_word("INDEX") {
            let mut idx_name = None;
            if !self.at_sym("(")
                && matches!(self.peek(), Some(Tok::Word(_)) | Some(Tok::QuotedIdent(_)))
            {
                idx_name = Some(self.ident()?);
            }
            let cols = self.parse_index_specs()?;
            let name = idx_name.unwrap_or_else(|| cols.first().map(|c| c.0.clone()).unwrap_or_default());
            indexes.push((name, cols, false));
            return Ok(None);
        }

        // CHECK / FULLTEXT / SPATIAL: accepted and ignored
        self.skip_until_top_level(&[","])?;
        Ok(None)
    }

    fn parse_alter(&mut self) -> SqlResult<Stmt> {
        if !self.eat_word("TABLE") {
            self.drain();
            return Ok(Stmt::Noop {
                kind: "ALTER".to_string(),
            });
        }
        let table = self.parse_column_name()?;
        let mut add_foreign_keys = Vec::new();
        let mut drop_foreign_keys = Vec::new();
        let mut column_ops = Vec::new();
        let mut table_comment: Option<String> = None;
        loop {
            if self.eat_word("COMMENT") {
                let _ = self.eat_sym("=");
                table_comment = Some(self.parse_string_literal()?);
            } else if self.eat_word("ADD") {
                let mut cname: Option<String> = None;
                if self.eat_word("CONSTRAINT")
                    && matches!(self.peek(), Some(Tok::Word(_)) | Some(Tok::QuotedIdent(_)))
                    && !self.is_word("FOREIGN")
                {
                    cname = Some(self.ident()?);
                }
                if self.eat_word("CHECK") {
                    self.expect_sym("(")?;
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.advance() {
                            Some(Tok::Sym(ref x)) if x == "(" => depth += 1,
                            Some(Tok::Sym(ref x)) if x == ")" => depth -= 1,
                            Some(_) => {}
                            None => return Err(self.syntax_near(")")),
                        }
                    }
                } else if self.eat_word("FOREIGN") {
                    add_foreign_keys.push(self.parse_fk_constraint_tail(cname)?);
                } else if self.eat_word("KEY") || self.eat_word("INDEX") {
                    let name = if !self.at_sym("(") {
                        Some(self.ident()?)
                    } else {
                        None
                    };
                    let cols = self.parse_index_specs()?;
                    let idx_name = name.unwrap_or_else(|| cols.first().map(|c| c.0.clone()).unwrap_or_default());
                    self.skip_until_top_level(&[","])?;
                    column_ops.push(AlterColumnOp::AddIndex { name: idx_name, cols, unique: false });
                } else if self.eat_word("UNIQUE") {
                    self.eat_word("KEY");
                    self.eat_word("INDEX");
                    let name = if !self.at_sym("(") {
                        Some(self.ident()?)
                    } else {
                        None
                    };
                    let cols = self.parse_index_specs()?;
                    let idx_name = name.unwrap_or_else(|| cols.first().map(|c| c.0.clone()).unwrap_or_default());
                    self.skip_until_top_level(&[","])?;
                    column_ops.push(AlterColumnOp::AddIndex { name: idx_name, cols, unique: true });
                } else if self.eat_word("PRIMARY") {
                    self.expect_word("KEY")?;
                    let cols = self.parse_index_specs()?;
                    self.skip_until_top_level(&[","])?;
                    column_ops.push(AlterColumnOp::AddPrimary(cols));
                } else {
                    self.eat_word("COLUMN");
                    let has_paren = self.eat_sym("(");
                    let (col, _) = self.parse_column_def()?;
                    if has_paren {
                        self.expect_sym(")")?;
                    }
                    column_ops.push(AlterColumnOp::Add(col));
                }
            } else if self.eat_word("MODIFY") {
                self.eat_word("COLUMN");
                let (col, _) = self.parse_column_def()?;
                column_ops.push(AlterColumnOp::Modify(col));
            } else if self.eat_word("CHANGE") {
                self.eat_word("COLUMN");
                let old = self.ident()?;
                let (new_col, _) = self.parse_column_def()?;
                column_ops.push(AlterColumnOp::Change { old, new: new_col });
            } else if self.eat_word("DROP") {
                if self.eat_word("FOREIGN") {
                    self.expect_word("KEY")?;
                    drop_foreign_keys.push(self.ident()?);
                } else if self.eat_word("CONSTRAINT") {
                    drop_foreign_keys.push(self.ident()?);
                } else if self.eat_word("INDEX") || self.eat_word("KEY") {
                    let name = self.ident()?;
                    column_ops.push(AlterColumnOp::DropIndex(name));
                    self.skip_until_top_level(&[","])?;
                } else if self.eat_word("PRIMARY") {
                    self.expect_word("KEY")?;
                    column_ops.push(AlterColumnOp::DropPrimary);
                } else {
                    self.eat_word("COLUMN");
                    let name = self.ident()?;
                    column_ops.push(AlterColumnOp::Drop(name));
                }
            } else {
                self.skip_until_top_level(&[","])?;
            }
            if self.eat_sym(",") {
                continue;
            }
            self.drain();
            break;
        }
        if add_foreign_keys.is_empty()
            && drop_foreign_keys.is_empty()
            && column_ops.is_empty()
            && table_comment.is_none()
        {
            return Ok(Stmt::Noop {
                kind: "ALTER".to_string(),
            });
        }
        Ok(Stmt::AlterTable {
            table,
            add_foreign_keys,
            drop_foreign_keys,
            column_ops,
            comment: table_comment,
        })
    }

    fn parse_if_not_exists(&mut self) -> SqlResult<bool> {
        if self.eat_word("IF") {
            self.expect_word("NOT")?;
            self.expect_word("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Consume tokens until one of `stops` is seen at nesting depth 0.
    fn skip_until_top_level(&mut self, stops: &[&str]) -> SqlResult<()> {
        let mut depth = 0i32;
        while let Some(t) = self.peek().cloned() {
            match &t {
                Tok::Sym(s) if s == "(" => {
                    depth += 1;
                    self.advance();
                }
                Tok::Sym(s) if s == ")" => {
                    if depth == 0 {
                        return Ok(());
                    }
                    depth -= 1;
                    self.advance();
                }
                Tok::Sym(s) if depth == 0 && stops.contains(&s.as_str()) => return Ok(()),
                _ => {
                    self.advance();
                }
            }
        }
        Ok(())
    }

    fn parse_column_def(&mut self) -> SqlResult<(Column, Option<ForeignKey>)> {
        let name = self.ident()?;
        let (ty, type_name) = self.parse_data_type_named()?;
        let mut col = Column::new(&name, ty);
        col.type_name = type_name.into();
        let mut inline_fk: Option<ForeignKey> = None;
        loop {
            if self.is_word("NOT") && self.peek_at(1).map(|t| tok_is_word(t, "NULL")).unwrap_or(false)
            {
                self.advance();
                self.advance();
                col.nullable = false;
            } else if self.eat_word("NULL") {
                col.nullable = true;
            } else if self.eat_word("AUTO_INCREMENT") {
                col.auto_increment = true;
                col.nullable = false;
            } else if self.eat_word("PRIMARY") {
                self.eat_word("KEY");
                col.primary_key = true;
                col.nullable = false;
            } else if self.eat_word("UNIQUE") {
                self.eat_word("KEY");
                col.unique = true;
            } else if self.eat_word("KEY") {
                // column-level KEY
            } else if self.eat_word("DEFAULT") {
                col.default = self.parse_default_value()?;
            } else if self.eat_word("REFERENCES") {
                inline_fk = Some(self.parse_references_tail(String::new(), vec![name.clone()])?);
            } else if self.eat_word("CONSTRAINT") {
                let cname = if self.is_word("REFERENCES") {
                    String::new()
                } else {
                    self.ident()?
                };
                self.expect_word("REFERENCES")?;
                inline_fk = Some(self.parse_references_tail(cname, vec![name.clone()])?);
            } else if self.eat_any_word(&["UNSIGNED", "SIGNED", "ZEROFILL", "VISIBLE", "INVISIBLE"]) {
                // ignored modifiers
            } else if self.eat_word("COMMENT") {
                col.comment = self.parse_string_literal()?.into();
            } else if self.eat_word("COLLATE") {
                self.ident()?;
            } else if self.eat_word("CHARACTER") {
                self.expect_word("SET")?;
                self.ident()?;
            } else if self.eat_word("ON") {
                // ON UPDATE CURRENT_TIMESTAMP
                self.eat_word("UPDATE");
                self.advance();
            } else if self.eat_word("BINARY") {
                // ignored
            } else {
                break;
            }
        }
        Ok((col, inline_fk))
    }

    fn parse_default_value(&mut self) -> SqlResult<Option<Value>> {
        match self.advance() {
            Some(Tok::Str(s)) => Ok(Some(Value::Str(s))),
            Some(Tok::Num(n)) => Ok(Some(number_value(&n))),
            Some(Tok::Sym(s)) if s == "-" => match self.advance() {
                Some(Tok::Num(n)) => Ok(Some(match number_value(&n) {
                    Value::Int(i) => Value::Int(-i),
                    Value::Double(d) => Value::Double(-d),
                    Value::Decimal(d, sc) => Value::Decimal(-d, sc),
                    other => other,
                })),
                _ => Err(self.syntax_near("a number")),
            },
            Some(Tok::Word(w)) if w.eq_ignore_ascii_case("NULL") => Ok(None),
            Some(Tok::Word(w)) if w.eq_ignore_ascii_case("TRUE") => Ok(Some(Value::Int(1))),
            Some(Tok::Word(w)) if w.eq_ignore_ascii_case("FALSE") => Ok(Some(Value::Int(0))),
            Some(Tok::Word(w)) if w.eq_ignore_ascii_case("CURRENT_TIMESTAMP") => Ok(None),
            other => Err(MysqlError::syntax(format!(
                "unsupported DEFAULT value: {:?}",
                other
            ))),
        }
    }

    fn parse_cast_type(&mut self) -> SqlResult<DataType> {
        if self.eat_any_word(&["SIGNED", "UNSIGNED"]) {
            self.eat_word("INTEGER");
            return Ok(DataType::BigInt);
        }
        if self.eat_word("CHAR") || self.eat_word("NCHAR") {
            if self.eat_sym("(") {
                let n = self.parse_u64()?;
                self.expect_sym(")")?;
                return Ok(DataType::VarChar(n as u32));
            }
            return Ok(DataType::VarChar(255));
        }
        if self.eat_word("BINARY") {
            if self.eat_sym("(") {
                let _ = self.parse_u64()?;
                self.expect_sym(")")?;
            }
            return Ok(DataType::Blob);
        }
        self.parse_data_type()
    }

    fn parse_data_type(&mut self) -> SqlResult<DataType> {
        Ok(self.parse_data_type_named()?.0)
    }

    fn parse_data_type_named(&mut self) -> SqlResult<(DataType, String)> {
        let word = match self.advance() {
            Some(Tok::Word(w)) => w.to_ascii_uppercase(),
            _ => return Err(self.syntax_near("a column type")),
        };
        let mut base = match word.as_str() {
            "INT" | "INTEGER" | "MEDIUMINT" | "SMALLINT" | "TINYINT" | "INT4" | "INT2"
            | "BOOL" | "BOOLEAN" => DataType::Int,
            "BIGINT" | "INT8" => DataType::BigInt,
            "DOUBLE" | "FLOAT" | "REAL" => DataType::Double,
            "DECIMAL" | "NUMERIC" | "FIXED" => DataType::Decimal {
                precision: 10,
                scale: 0,
            },
            "VARCHAR" | "CHAR" | "CHARACTER" | "NVARCHAR" | "NCHAR" => DataType::VarChar(255),
            "TEXT" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" | "JSON" | "GEOMETRY"
            | "ENUM" | "SET" => DataType::Text,
            "BIT" => DataType::Int,
            "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BINARY" | "VARBINARY" => {
                DataType::Blob
            }
            "DATE" => DataType::Date,
            "DATETIME" | "TIMESTAMP" => DataType::DateTime,
            "TIME" => DataType::Time,
            "YEAR" => DataType::VarChar(4),
            other => {
                return Err(MysqlError::syntax(format!(
                    "unsupported column type '{}'",
                    other
                )))
            }
        };
        let mut args_str: Vec<String> = Vec::new();
        let mut nums: Vec<u32> = Vec::new();
        if self.eat_sym("(") {
            loop {
                match self.advance() {
                    Some(Tok::Num(n)) => {
                        if let Ok(v) = n.parse::<u32>() {
                            nums.push(v);
                        }
                        args_str.push(n);
                    }
                    Some(Tok::Str(s)) => {
                        args_str.push(format!("'{}'", s.replace('\'', "''")));
                    }
                    Some(Tok::Sym(s)) if s == ")" => break,
                    Some(Tok::Sym(s)) if s == "," => {}
                    _ => return Err(self.syntax_near("a type length")),
                }
            }
            if word == "BINARY" || word == "VARBINARY" {
                if let Some(n) = nums.first() {
                    if *n > 65535 {
                        return Err(MysqlError::new(
                            1074,
                            "42000",
                            format!("length is {} but max allowed is 65535", n),
                        ));
                    }
                }
            }
            if matches!(base, DataType::DateTime | DataType::Time) {
                if let Some(n) = nums.first() {
                    if *n > 6 {
                        return Err(MysqlError::new(
                            1426,
                            "42000",
                            format!("Too-big precision {} specified. Maximum is 6.", n),
                        ));
                    }
                }
            }
            match base {
                DataType::VarChar(_) => {
                    if let Some(n) = nums.first() {
                        base = DataType::VarChar((*n).clamp(1, 65535));
                    }
                }
                DataType::Decimal { .. } => {
                    let raw_precision = nums.first().copied().unwrap_or(10);
                    let raw_scale = nums.get(1).copied().unwrap_or(0);
                    if raw_scale > 30 {
                        return Err(MysqlError::new(
                            1425,
                            "42000",
                            format!("Too big scale {} specified. Maximum is 30.", raw_scale),
                        ));
                    }
                    if raw_precision > 65 {
                        return Err(MysqlError::new(
                            1426,
                            "42000",
                            format!("Too-big precision {} specified. Maximum is 65.", raw_precision),
                        ));
                    }
                    if raw_scale > raw_precision {
                        return Err(MysqlError::new(
                            1425,
                            "42000",
                            format!("Too big scale {} specified for column. Maximum is {}.", raw_scale, raw_precision),
                        ));
                    }
                    let precision = raw_precision.max(1) as u8;
                    let scale = raw_scale.min(precision as u32) as u8;
                    base = DataType::Decimal { precision, scale };
                }
                DataType::Text | DataType::Blob => {}
                _ => {}
            }
        }
        let mut unsigned = false;
        let mut zerofill = false;
        loop {
            if self.eat_word("UNSIGNED") {
                unsigned = true;
            } else if self.eat_word("ZEROFILL") {
                zerofill = true;
            } else if self.eat_word("SIGNED") {
            } else {
                break;
            }
        }
        let argtxt = args_str.join(",");
        let lower = word.to_ascii_lowercase();
        let mut disp = match word.as_str() {
            "INT" | "INTEGER" => "int".to_string(),
            "MEDIUMINT" => "mediumint".to_string(),
            "SMALLINT" => "smallint".to_string(),
            "TINYINT" => {
                if argtxt.is_empty() {
                    "tinyint".to_string()
                } else {
                    format!("tinyint({})", argtxt)
                }
            }
            "INT4" => "int".to_string(),
            "INT2" => "smallint".to_string(),
            "BIGINT" | "INT8" => "bigint".to_string(),
            "BOOL" | "BOOLEAN" => "tinyint(1)".to_string(),
            "FLOAT" | "REAL" => "float".to_string(),
            "DOUBLE" => "double".to_string(),
            "DECIMAL" | "NUMERIC" | "FIXED" => {
                let p = nums.first().copied().unwrap_or(10);
                let s = nums.get(1).copied().unwrap_or(0).min(p);
                format!("decimal({},{})", p, s)
            }
            "VARCHAR" | "NVARCHAR" => {
                let n = nums.first().copied().unwrap_or(255);
                format!("varchar({})", n.min(65535))
            }
            "CHAR" | "CHARACTER" | "NCHAR" => {
                let n = nums.first().copied().unwrap_or(1);
                format!("char({})", n.min(255))
            }
            "ENUM" | "SET" => format!("{}({})", lower, argtxt),
            "BIT" => {
                if argtxt.is_empty() {
                    "bit".to_string()
                } else {
                    format!("bit({})", argtxt)
                }
            }
            "DATETIME" | "TIMESTAMP" | "TIME" => {
                if args_str.is_empty() {
                    lower
                } else {
                    format!("{}({})", lower, argtxt)
                }
            }
            "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BINARY" | "VARBINARY" => {
                if (word == "BINARY" || word == "VARBINARY") && !argtxt.is_empty() {
                    format!("{}({})", lower, argtxt)
                } else {
                    lower
                }
            }
            _ => lower,
        };
        if unsigned {
            disp.push_str(" unsigned");
        }
        if zerofill {
            disp.push_str(" zerofill");
        }
        Ok((base, disp))
    }

    fn parse_insert(&mut self) -> SqlResult<Stmt> {
        self.eat_any_word(&["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE"]);
        self.eat_word("INTO");
        let table = self.parse_column_name()?;

        if self.at_sym("(")
            && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("VALUES"))
        {
            self.advance();
            self.advance();
            let mut rows = Vec::new();
            loop {
                self.eat_word("ROW");
                self.expect_sym("(")?;
                let mut vals = Vec::new();
                if !self.at_sym(")") {
                    loop {
                        vals.push(self.parse_expr()?);
                        if self.eat_sym(",") {
                            continue;
                        }
                        break;
                    }
                }
                self.expect_sym(")")?;
                rows.push(vals);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
            self.expect_sym(")")?;
            return Ok(Stmt::Insert { table, columns: None, rows });
        }
        if self.at_sym("(") {
            let columns = self.parse_ident_list()?;
            self.parse_insert_values(table, Some(columns))
        } else if self.eat_word("VALUES") || self.eat_word("VALUE") {
            self.parse_value_tuples(table, None)
        } else if self.eat_word("SET") {
            let mut cols = Vec::new();
            let mut vals = Vec::new();
            loop {
                cols.push(self.ident()?);
                if !self.eat_sym("=") && !self.eat_sym(":=") {
                    return Err(self.syntax_near("="));
                }
                vals.push(self.parse_expr()?);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
            Ok(Stmt::Insert {
                table,
                columns: Some(cols),
                rows: vec![vals],
            })
        } else if self.is_word("SELECT") || self.is_word("WITH") {
            let query = self.parse_select()?;
            Ok(Stmt::InsertSelect {
                table,
                columns: None,
                query: Box::new(query),
            })
        } else {
            Err(self.syntax_near("VALUES"))
        }
    }

    fn parse_insert_values(&mut self, table: String, columns: Option<Vec<String>>) -> SqlResult<Stmt> {
        if self.eat_word("VALUES") || self.eat_word("VALUE") {
            self.parse_value_tuples(table, columns)
        } else if self.is_word("SELECT") || self.is_word("WITH") {
            let query = self.parse_select()?;
            Ok(Stmt::InsertSelect {
                table,
                columns,
                query: Box::new(query),
            })
        } else if self.at_sym("(") {
            // INSERT INTO t (a,b) (SELECT ...) not common; try select in parens
            let save = self.pos;
            self.advance();
            if self.is_word("SELECT") || self.is_word("WITH") {
                let query = self.parse_select()?;
                self.expect_sym(")")?;
                return Ok(Stmt::InsertSelect {
                    table,
                    columns,
                    query: Box::new(query),
                });
            }
            self.pos = save;
            Err(self.syntax_near("VALUES"))
        } else {
            Err(self.syntax_near("VALUES"))
        }
    }

    fn parse_value_tuples(&mut self, table: String, columns: Option<Vec<String>>) -> SqlResult<Stmt> {
        let mut rows = Vec::new();
        loop {
            self.eat_word("ROW");
            self.expect_sym("(")?;
            let mut vals = Vec::new();
            if !self.at_sym(")") {
                loop {
                    vals.push(self.parse_expr()?);
                    if self.eat_sym(",") {
                        continue;
                    }
                    break;
                }
            }
            self.expect_sym(")")?;
            rows.push(vals);
            if self.eat_sym(",") {
                continue;
            }
            break;
        }
        if self.is_word("ON") {
            self.advance();
            self.expect_word("DUPLICATE")?;
            self.expect_word("KEY")?;
            self.expect_word("UPDATE")?;
            let mut updates = Vec::new();
            loop {
                let col = self.ident()?;
                if !self.eat_sym("=") && !self.eat_sym(":=") {
                    return Err(self.syntax_near("="));
                }
                let expr = self.parse_expr()?;
                updates.push((col, expr));
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
            return Ok(Stmt::InsertOnDup {
                table,
                columns,
                rows,
                updates,
            });
        }
        Ok(Stmt::Insert {
            table,
            columns,
            rows,
        })
    }

    fn parse_ident_list(&mut self) -> SqlResult<Vec<String>> {
        self.expect_sym("(")?;
        let mut cols = Vec::new();
        loop {
            if self.eat_sym(")") {
                break;
            }
            cols.push(self.ident()?);
            if self.eat_sym(",") {
                continue;
            }
            self.expect_sym(")")?;
            break;
        }
        Ok(cols)
    }

    fn parse_select(&mut self) -> SqlResult<SelectStmt> {
        let ctes = self.parse_with_clause()?;
        let mut sel = self.parse_union_except()?;
        if !ctes.is_empty() {
            if !sel.ctes.is_empty() {
                return Err(self.syntax_near("WITH"));
            }
            sel.ctes = ctes;
        }
        // Query-level ORDER BY / LIMIT / OFFSET / locking clauses.  In a
        // compound query these apply to the whole compound result; a
        // parenthesized branch keeps its own clauses inside `SetBranch.stmt`
        // or `left_branch`.
        let mut order = Vec::new();
        if self.eat_word("ORDER") {
            self.expect_word("BY")?;
            loop {
                order.push(self.parse_order_item()?);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
        }
        let lim = self.parse_limit()?;
        let mut lock = None;
        loop {
            if self.eat_word("FOR") {
                let mode = if self.eat_word("UPDATE") {
                    SelectLock::Update
                } else if self.eat_word("SHARE") {
                    SelectLock::Share
                } else {
                    return Err(self.syntax_near("UPDATE or SHARE"));
                };
                if self.eat_word("OF") {
                    loop {
                        let _ = self.parse_column_name()?;
                        if !self.eat_sym(",") {
                            break;
                        }
                    }
                }
                if !self.eat_word("NOWAIT") && self.eat_word("SKIP") {
                    self.expect_word("LOCKED")?;
                }
                lock = Some(mode);
                continue;
            }
            if self.eat_word("LOCK") {
                self.expect_word("IN")?;
                self.expect_word("SHARE")?;
                self.expect_word("MODE")?;
                lock = Some(SelectLock::Share);
                continue;
            }
            break;
        }
        if !order.is_empty()
            || lim.limit.is_some()
            || lim.limit_param.is_some()
            || lim.offset != 0
            || lim.offset_param.is_some()
        {
            sel.order = order;
            sel.limit = lim.limit;
            sel.offset = lim.offset;
            sel.limit_param = lim.limit_param;
            sel.offset_param = lim.offset_param;
        }
        if lock.is_some() {
            sel.lock = lock;
        }
        Ok(sel)
    }

    fn combine_compound(left: SelectStmt, op: SetOpKind, all: bool, right: SelectStmt) -> SelectStmt {
        let plain_leaf = left.set_ops.is_empty()
            && left.left_branch.is_none()
            && left.ctes.is_empty()
            && left.order.is_empty()
            && left.limit.is_none()
            && left.limit_param.is_none()
            && left.offset == 0
            && left.offset_param.is_none();
        let branch = SetBranch {
            op,
            all,
            stmt: right,
        };
        if plain_leaf {
            let mut left = left;
            left.set_ops.push(branch);
            left
        } else {
            let mut left = left;
            let (order, limit, offset, limit_param, offset_param) = if !left.set_ops.is_empty()
                && (!left.order.is_empty()
                    || left.limit.is_some()
                    || left.limit_param.is_some()
                    || left.offset != 0
                    || left.offset_param.is_some())
            {
                (
                    std::mem::take(&mut left.order),
                    left.limit.take(),
                    std::mem::replace(&mut left.offset, 0),
                    left.limit_param.take(),
                    left.offset_param.take(),
                )
            } else {
                (Vec::new(), None, 0, None, None)
            };
            SelectStmt {
                ctes: Vec::new(),
                set_ops: vec![branch],
                left_branch: Some(Box::new(left)),
                items: Vec::new(),
                distinct: false,
                table: None,
                derived: None,
                values: None,
                table_alias: None,
                table_alias_cols: Vec::new(),
                joins: Vec::new(),
                filter: None,
                order,
                limit,
                offset,
                limit_param,
                offset_param,
                group_by: Vec::new(),
                having: None,
                into: None,
                lock: None,
            }
        }
    }

    fn parse_with_clause(&mut self) -> SqlResult<Vec<Cte>> {
        if !self.eat_word("WITH") {
            return Ok(Vec::new());
        }
        let recursive = self.eat_word("RECURSIVE");
        let mut ctes = Vec::new();
        loop {
            let name = self.ident()?;
            let mut columns = Vec::new();
            if self.at_sym("(") {
                columns = self.parse_ident_list()?;
            }
            self.expect_word("AS")?;
            self.expect_sym("(")?;
            let query = self.parse_select()?;
            self.expect_sym(")")?;
            ctes.push(Cte {
                name,
                columns,
                query,
                recursive,
            });
            if self.eat_sym(",") {
                continue;
            }
            break;
        }
        Ok(ctes)
    }

    fn parse_union_except(&mut self) -> SqlResult<SelectStmt> {
        let mut left = self.parse_intersect()?;
        loop {
            let op = if self.eat_word("UNION") {
                SetOpKind::Union
            } else if self.eat_word("EXCEPT") {
                SetOpKind::Except
            } else {
                break;
            };
            let all = self.eat_word("ALL");
            if !all {
                self.eat_word("DISTINCT");
            }
            let right = self.parse_intersect()?;
            left = Self::combine_compound(left, op, all, right);
        }
        Ok(left)
    }

    fn parse_intersect(&mut self) -> SqlResult<SelectStmt> {
        let mut left = self.parse_select_primary()?;
        loop {
            if !self.eat_word("INTERSECT") {
                break;
            }
            let all = self.eat_word("ALL");
            if !all {
                self.eat_word("DISTINCT");
            }
            let right = self.parse_select_primary()?;
            left = Self::combine_compound(left, SetOpKind::Intersect, all, right);
        }
        Ok(left)
    }

    fn parse_select_primary(&mut self) -> SqlResult<SelectStmt> {
        if self.eat_sym("(") {
            let sel = self.parse_select()?;
            self.expect_sym(")")?;
            return Ok(sel);
        }
        if self.is_word("VALUES") {
            return self.parse_values_select_core();
        }
        self.parse_select_core()
    }

    fn parse_values_select_core(&mut self) -> SqlResult<SelectStmt> {
        self.expect_word("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.eat_word("ROW");
            self.expect_sym("(")?;
            let mut vals = Vec::new();
            if !self.at_sym(")") {
                loop {
                    vals.push(self.parse_expr()?);
                    if self.eat_sym(",") {
                        continue;
                    }
                    break;
                }
            }
            self.expect_sym(")")?;
            rows.push(vals);
            if self.eat_sym(",") {
                continue;
            }
            break;
        }
        Ok(SelectStmt {
            ctes: Vec::new(),
            set_ops: Vec::new(),
            left_branch: None,
            items: vec![SelectItem::Star],
            distinct: false,
            table: None,
            derived: None,
            values: Some(rows),
            table_alias: None,
            table_alias_cols: Vec::new(),
            joins: Vec::new(),
            filter: None,
            order: Vec::new(),
            limit: None,
            offset: 0,
            limit_param: None,
            offset_param: None,
            group_by: Vec::new(),
            having: None,
            into: None,
            lock: None,
        })
    }

    fn parse_select_core(&mut self) -> SqlResult<SelectStmt> {
        self.expect_word("SELECT")?;
        let mut distinct = false;
        loop {
            if self.eat_word("DISTINCT") || self.eat_word("DISTINCTROW") {
                distinct = true;
            } else if self.eat_any_word(&[
                "ALL",
                "STRAIGHT_JOIN",
                "SQL_NO_CACHE",
                "SQL_CACHE",
                "SQL_CALC_FOUND_ROWS",
                "HIGH_PRIORITY",
                "SQL_SMALL_RESULT",
                "SQL_BIG_RESULT",
                "SQL_BUFFER_RESULT",
            ]) {
            } else {
                break;
            }
        }

        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
            if self.eat_sym(",") {
                continue;
            }
            break;
        }

        let into = if self.eat_word("INTO") {
            let mut targets = Vec::new();
            loop {
                let t = self.ident()?;
                targets.push(t);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
            Some(targets)
        } else {
            None
        };

        let mut table_alias = None;
        let mut table_alias_cols = Vec::new();
        let mut joins = Vec::new();
        let mut derived: Option<Box<SelectStmt>> = None;
        let values: Option<Vec<Vec<Expr>>> = None;
        let mut stored_table = None;
        if self.eat_word("FROM") {
            if self.at_sym("(") {
                self.advance();
                if self.is_word("SELECT")
                    || self.is_word("WITH")
                    || self.is_word("VALUES")
                    || self.at_sym("(")
                {
                    let sub = self.parse_select()?;
                    self.expect_sym(")")?;
                    derived = Some(Box::new(sub));
                    table_alias = self.parse_alias()?;
                    if self.at_sym("(") {
                        table_alias_cols = self.parse_ident_list()?;
                    }
                    joins = self.parse_joins()?;
                } else {
                    let name = self.parse_column_name()?;
                    table_alias = self.parse_alias()?;
                    joins = self.parse_joins()?;
                    self.expect_sym(")")?;
                    let mut outer = self.parse_joins()?;
                    joins.append(&mut outer);
                    stored_table = Some(name);
                }
            } else {
                let name = self.parse_column_name()?;
                if self.is_word("AS")
                    && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("OF"))
                {
                    if matches!(self.peek_at(2), Some(Tok::Sym(s)) if s == "(") {
                        return Err(MysqlError::new(
                            1235,
                            "42000",
                            "invalid AS OF expression type",
                        ));
                    }
                    return Err(MysqlError::new(
                        1235,
                        "42000",
                        "AS OF is not supported by yasql",
                    ));
                }
                table_alias = self.parse_alias()?;
                if self.at_sym("(") {
                    table_alias_cols = self.parse_ident_list()?;
                }
                joins = self.parse_joins()?;
                stored_table = Some(name);
            }
        }
        let table = stored_table;

        let filter = if self.eat_word("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat_word("GROUP") {
            self.expect_word("BY")?;
            loop {
                group_by.push(self.parse_expr()?);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
        }
        let having = if self.eat_word("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        if self.is_word("WINDOW") {
            return Err(MysqlError::new(
                1235,
                "42000",
                "named WINDOW clauses are not supported by yasql",
            ));
        }
        Ok(SelectStmt {
            ctes: Vec::new(),
            set_ops: Vec::new(),
            left_branch: None,
            items,
            distinct,
            table,
            derived,
            values,
            table_alias,
            table_alias_cols,
            joins,
            filter,
            order: Vec::new(),
            limit: None,
            offset: 0,
            limit_param: None,
            offset_param: None,
            group_by,
            having,
            into,
            lock: None,
        })
    }

    /// `[INNER|CROSS] JOIN t [alias] [ON expr | USING (cols)]`,
    /// `LEFT|RIGHT [OUTER] JOIN ...`, `NATURAL [LEFT|RIGHT] [OUTER] JOIN ...`.
    fn parse_joins(&mut self) -> SqlResult<Vec<JoinClause>> {
        let mut joins = Vec::new();
        loop {
            if self.eat_sym(",") {
                let table = self.parse_column_name()?;
                let alias = self.parse_alias()?;
                joins.push(JoinClause {
                    kind: JoinKind::Inner,
                    natural: false,
                    table,
                    alias,
                    on: None,
                    using: None,
                });
                continue;
            }
            let natural = self.eat_word("NATURAL");
            let kind = if self.eat_word("JOIN") {
                JoinKind::Inner
            } else if self.eat_word("INNER") || self.eat_word("CROSS") {
                self.expect_word("JOIN")?;
                JoinKind::Inner
            } else if self.eat_word("LEFT") {
                self.eat_word("OUTER");
                self.expect_word("JOIN")?;
                JoinKind::Left
            } else if self.eat_word("RIGHT") {
                self.eat_word("OUTER");
                self.expect_word("JOIN")?;
                JoinKind::Right
            } else if self.is_any_word(&["STRAIGHT_JOIN", "LATERAL", "FULL"]) {
                return Err(MysqlError::new(
                    1235,
                    "42000",
                    "STRAIGHT_JOIN/LATERAL/FULL JOIN variants are not supported by yasql",
                ));
            } else if natural {
                return Err(self.syntax_near("LEFT, RIGHT or JOIN after NATURAL"));
            } else {
                break;
            };

            let table = self.parse_column_name()?;
            let alias = self.parse_alias()?;
            let mut on = None;
            let mut using = None;
            if natural {
                if self.is_word("ON") || self.is_word("USING") {
                    return Err(self.syntax_near("NATURAL JOIN does not accept ON/USING"));
                }
            } else if self.eat_word("ON") {
                on = Some(self.parse_expr()?);
            } else if self.eat_word("USING") {
                self.expect_sym("(")?;
                let mut cols = Vec::new();
                loop {
                    cols.push(self.ident()?);
                    if self.eat_sym(",") {
                        continue;
                    }
                    break;
                }
                self.expect_sym(")")?;
                using = Some(cols);
            }
            joins.push(JoinClause {
                kind,
                natural,
                table,
                alias,
                on,
                using,
            });
        }
        Ok(joins)
    }

    fn parse_select_item(&mut self) -> SqlResult<SelectItem> {
        if self.eat_sym("*") {
            return Ok(SelectItem::Star);
        }
        if let (Some(Tok::Word(_)), Some(Tok::Sym(dot)), Some(Tok::Sym(star))) =
            (self.peek(), self.peek_at(1), self.peek_at(2))
        {
            if dot == "." && star == "*" {
                self.pos += 3;
                return Ok(SelectItem::Star);
            }
        }

        let start = self.pos;
        let expr = self.parse_expr()?;
        let alias = self.parse_alias()?;
        if alias.is_none() {
            if let Expr::Col(name) = &expr {
                return Ok(SelectItem::Col(name.clone()));
            }
        }
        let _ = start;
        Ok(SelectItem::Expr(expr, alias))
    }

    fn parse_window_spec(&mut self, func: Expr) -> SqlResult<Expr> {
        if let Expr::Func(fname, fargs) = &func {
            let is_distinct = fargs.iter().any(|a| {
                matches!(a, Expr::Func(n, _) if n.eq_ignore_ascii_case("__DISTINCT"))
            });
            if is_distinct
                && !matches!(fname.to_ascii_uppercase().as_str(), "MIN" | "MAX")
            {
                return Err(MysqlError::new(
                    1235,
                    "42000",
                    "This version of MySQL doesn't yet support '<window function>(DISTINCT ..)' (errno 1235) (sqlstate 42000)",
                ));
            }
        }
        self.expect_sym("(")?;
        let mut partition_by = Vec::new();
        if self.eat_word("PARTITION") {
            self.expect_word("BY")?;
            loop {
                partition_by.push(self.parse_expr()?);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
        }
        let mut order_by = Vec::new();
        if self.eat_word("ORDER") {
            self.expect_word("BY")?;
            loop {
                let e = self.parse_expr()?;
                let asc = if self.eat_word("ASC") {
                    true
                } else {
                    !self.eat_word("DESC")
                };
                order_by.push((e, asc));
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
        }
        let frame = if self.eat_word("ROWS") {
            Some(self.parse_window_frame(WindowUnits::Rows)?)
        } else if self.eat_word("RANGE") {
            Some(self.parse_window_frame(WindowUnits::Range)?)
        } else {
            None
        };
        self.expect_sym(")")?;
        Ok(Expr::Window {
            func: Box::new(func),
            partition_by,
            order_by,
            frame,
        })
    }

    fn parse_window_frame(&mut self, units: WindowUnits) -> SqlResult<WindowFrame> {
        let (start, end) = if self.eat_word("BETWEEN") {
            let start = self.parse_frame_bound()?;
            self.expect_word("AND")?;
            let end = self.parse_frame_bound()?;
            (start, end)
        } else {
            let start = self.parse_frame_bound()?;
            (start, FrameBound::CurrentRow)
        };
        Ok(WindowFrame { units, start, end })
    }

    fn parse_frame_bound(&mut self) -> SqlResult<FrameBound> {
        if self.eat_word("UNBOUNDED") {
            if self.eat_word("PRECEDING") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            self.expect_word("FOLLOWING")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        if self.eat_word("CURRENT") {
            self.expect_word("ROW")?;
            return Ok(FrameBound::CurrentRow);
        }
        let e = self.parse_expr()?;
        let n = match &e {
            Expr::Lit(Value::Int(i)) => *i,
            Expr::Neg(inner) => match &**inner {
                Expr::Lit(Value::Int(i)) => -*i,
                _ => return Err(self.syntax_near("an integer frame offset")),
            },
            _ => return Err(self.syntax_near("an integer frame offset")),
        };
        if self.eat_word("PRECEDING") {
            Ok(FrameBound::Preceding(n))
        } else {
            self.expect_word("FOLLOWING")?;
            Ok(FrameBound::Following(n))
        }
    }

    fn parse_alias(&mut self) -> SqlResult<Option<String>> {
        if self.eat_word("AS") {
            return Ok(Some(self.ident()?));
        }
        match self.peek() {
            Some(Tok::Word(w)) if !CLAUSE_WORDS.contains(&w.to_ascii_uppercase().as_str()) => {
                let name = self.ident()?;
                Ok(Some(name))
            }
            Some(Tok::QuotedIdent(_)) => Ok(Some(self.ident()?)),
            _ => Ok(None),
        }
    }

    fn parse_order_item(&mut self) -> SqlResult<(String, bool)> {
        let start = self.pos;
        let e = self.parse_expr()?;
        let name = match &e {
            Expr::Lit(Value::Int(n)) => n.to_string(),
            Expr::Col(s) => s.clone(),
            _ => format!("__expr:{}", render_tokens(&self.toks[start..self.pos])),
        };
        let asc = if self.eat_word("ASC") {
            true
        } else {
            !self.eat_word("DESC")
        };
        Ok((name, asc))
    }

    /// Identifier that keeps any `table.` qualifier (for ORDER BY / references).
    fn parse_column_name(&mut self) -> SqlResult<String> {
        let mut name = match self.advance() {
            Some(Tok::Word(w)) => w,
            Some(Tok::QuotedIdent(q)) => q,
            _ => return Err(self.syntax_near("a column name")),
        };
        while self.at_sym(".") {
            if matches!(self.peek_at(1), Some(Tok::Sym(s)) if s == "*") {
                break;
            }
            self.advance();
            let part = match self.advance() {
                Some(Tok::Word(x)) => x,
                Some(Tok::QuotedIdent(q)) => q,
                _ => return Err(self.syntax_near("a column name")),
            };
            name.push('.');
            name.push_str(&part);
        }
        Ok(name)
    }

    fn parse_limit_value(&mut self) -> SqlResult<(Option<u64>, Option<u32>)> {
        match self.peek().cloned() {
            Some(Tok::Placeholder) => {
                self.advance();
                let idx = self.params;
                self.params += 1;
                Ok((None, Some(idx)))
            }
            Some(Tok::Sym(s)) if s == ":" => {
                self.advance();
                if matches!(self.peek(), Some(Tok::Word(_)) | Some(Tok::QuotedIdent(_))) {
                    self.advance();
                    let idx = self.params;
                    self.params += 1;
                    Ok((None, Some(idx)))
                } else {
                    Err(self.syntax_near("a bind variable name"))
                }
            }
            _ => Ok((Some(self.parse_u64()?), None)),
        }
    }

    fn parse_limit(&mut self) -> SqlResult<ParsedLimit> {
        if !self.eat_word("LIMIT") {
            return Ok(ParsedLimit::default());
        }
        let (first_n, first_p) = self.parse_limit_value()?;
        if self.eat_sym(",") {
            let (count_n, count_p) = self.parse_limit_value()?;
            // MySQL `LIMIT offset, count`
            Ok(ParsedLimit {
                limit: count_n,
                offset: first_n.unwrap_or(0),
                limit_param: count_p,
                offset_param: first_p,
            })
        } else if self.eat_word("OFFSET") {
            let (off_n, off_p) = self.parse_limit_value()?;
            Ok(ParsedLimit {
                limit: first_n,
                offset: off_n.unwrap_or(0),
                limit_param: first_p,
                offset_param: off_p,
            })
        } else {
            Ok(ParsedLimit {
                limit: first_n,
                offset: 0,
                limit_param: first_p,
                offset_param: None,
            })
        }
    }

    fn parse_update(&mut self) -> SqlResult<Stmt> {
        self.eat_any_word(&["LOW_PRIORITY", "IGNORE"]);
        let table = self.parse_column_name()?;
        let alias = self.parse_alias()?;
        let joins = self.parse_joins()?;
        self.expect_word("SET")?;
        let mut sets = Vec::new();
        loop {
            let col = self.parse_column_name()?;
            if !self.eat_sym("=") && !self.eat_sym(":=") {
                return Err(self.syntax_near("="));
            }
            let val = self.parse_expr()?;
            sets.push((col, val));
            if self.eat_sym(",") {
                continue;
            }
            break;
        }
        let filter = if self.eat_word("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        if !joins.is_empty() {
            return Ok(Stmt::UpdateJoin {
                table,
                alias,
                joins,
                sets,
                filter,
            });
        }
        // ORDER BY / LIMIT on UPDATE are accepted and ignored
        Ok(Stmt::Update {
            table,
            sets,
            filter,
        })
    }

    fn parse_delete(&mut self) -> SqlResult<Stmt> {
        self.eat_any_word(&["LOW_PRIORITY", "QUICK", "IGNORE"]);
        let mut targets: Vec<String> = Vec::new();
        let mut explicit_targets = false;
        if !self.is_word("FROM") {
            explicit_targets = true;
            loop {
                targets.push(self.parse_column_name()?);
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
            self.expect_word("FROM")?;
        } else {
            self.expect_word("FROM")?;
        }
        let first_table = self.parse_column_name()?;
        let first_alias = self.parse_alias()?;
        let mut table = first_table.clone();
        let mut alias = first_alias.clone();
        let joins;
        let using_multi;
        if self.eat_sym(",") {
            if targets.is_empty() {
                targets.push(first_alias.clone().unwrap_or_else(|| split_table_name(&first_table)));
            }
            loop {
                let t = self.parse_column_name()?;
                let a = self.parse_alias()?;
                targets.push(a.unwrap_or_else(|| split_table_name(&t)));
                if self.eat_sym(",") {
                    continue;
                }
                break;
            }
            self.expect_word("USING")?;
            using_multi = true;
            table = self.parse_column_name()?;
            alias = self.parse_alias()?;
            joins = self.parse_joins()?;
        } else if self.eat_word("USING") {
            using_multi = true;
            if targets.is_empty() {
                targets.push(first_alias.clone().unwrap_or_else(|| split_table_name(&first_table)));
            }
            table = self.parse_column_name()?;
            alias = self.parse_alias()?;
            joins = self.parse_joins()?;
        } else {
            using_multi = false;
            joins = self.parse_joins()?;
        }
        if explicit_targets || using_multi || !joins.is_empty() {
            if targets.is_empty() {
                targets.push(alias.clone().unwrap_or_else(|| split_table_name(&table)));
            }
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            return Ok(Stmt::DeleteJoin {
                targets,
                table,
                alias,
                joins,
                filter,
            });
        }
        let filter = if self.eat_word("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_word("ORDER") {
            self.expect_word("BY")?;
            loop {
                order_by.push(self.parse_order_item()?);
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        let lim = self.parse_limit()?;
        if lim.limit_param.is_some() || lim.offset_param.is_some() {
            return Err(MysqlError::syntax(
                "parameter placeholders are not supported in DELETE LIMIT",
            ));
        }
        Ok(Stmt::Delete {
            table,
            filter,
            order_by,
            limit: lim.limit,
        })
    }

    fn parse_isolation_phrase(&mut self) -> SqlResult<String> {
        let level = if self.eat_word("READ") {
            if self.eat_word("UNCOMMITTED") {
                "READ-UNCOMMITTED"
            } else if self.eat_word("COMMITTED") {
                "READ-COMMITTED"
            } else {
                return Err(self.syntax_near("UNCOMMITTED or COMMITTED"));
            }
        } else if self.eat_word("REPEATABLE") {
            self.expect_word("READ")?;
            "REPEATABLE-READ"
        } else if self.eat_word("SERIALIZABLE") {
            "SERIALIZABLE"
        } else {
            return Err(self.syntax_near("isolation level"));
        };
        Ok(level.to_string())
    }

    /// `SET [SESSION|GLOBAL|LOCAL] autocommit = ...`; `SET @var = expr`;
    /// `SET NEW.col = expr` (triggers); plain `SET name = expr` is a routine
    /// local assignment (ignored outside routines); all other SET forms are
    /// accepted and ignored.
    fn parse_set(&mut self) -> SqlResult<Stmt> {
        if self.eat_word("NAMES") {
            let charset = match self.advance() {
                Some(Tok::Str(s)) => s,
                Some(Tok::Word(w)) => w,
                _ => return Err(self.syntax_near("a character set")),
            };
            let mut collation = None;
            if self.eat_word("COLLATE") {
                if let Some(Tok::Word(w)) = self.advance() {
                    collation = Some(w);
                }
            }
            self.drain();
            return Ok(Stmt::SetNames { charset, collation });
        }
        if (self.is_word("CHARACTER") && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("SET")))
            || self.is_word("CHARSET")
        {
            self.advance();
            if self.is_word("SET") {
                self.advance();
            }
            let charset = match self.advance() {
                Some(Tok::Str(s)) => s,
                Some(Tok::Word(w)) => w,
                _ => return Err(self.syntax_near("a character set")),
            };
            self.drain();
            return Ok(Stmt::SetCharacterSet { charset });
        }
        if (self.is_word("SESSION") || self.is_word("GLOBAL"))
            && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("TRANSACTION"))
        {
            let global = self.is_word("GLOBAL");
            self.advance();
            self.advance();
            let mut level: Option<String> = None;
            let mut read_only: Option<bool> = None;
            loop {
                if self.eat_word("ISOLATION") {
                    self.expect_word("LEVEL")?;
                    level = Some(self.parse_isolation_phrase()?);
                } else if self.eat_word("READ") {
                    if self.eat_word("ONLY") {
                        read_only = Some(true);
                    } else if self.eat_word("WRITE") {
                        read_only = Some(false);
                    }
                } else {
                    break;
                }
                self.eat_sym(",");
            }
            self.drain();
            if let Some(level) = level {
                if read_only.is_some() {
                    return Ok(Stmt::SetTransaction {
                        global,
                        level: Some(level),
                        read_only,
                    });
                }
                return Ok(Stmt::SetIsolation { global, level });
            }
            if read_only.is_some() {
                return Ok(Stmt::SetTransaction {
                    global,
                    level: None,
                    read_only,
                });
            }
            return Ok(Stmt::Noop { kind: "SET TRANSACTION".to_string() });
        }
        if self.is_word("TRANSACTION") {
            self.advance();
            let mut level: Option<String> = None;
            let mut read_only: Option<bool> = None;
            loop {
                if self.eat_word("ISOLATION") {
                    self.expect_word("LEVEL")?;
                    level = Some(self.parse_isolation_phrase()?);
                } else if self.eat_word("READ") {
                    if self.eat_word("ONLY") {
                        read_only = Some(true);
                    } else if self.eat_word("WRITE") {
                        read_only = Some(false);
                    }
                } else {
                    break;
                }
                self.eat_sym(",");
            }
            self.drain();
            if level.is_some() || read_only.is_some() {
                return Ok(Stmt::SetTransaction { global: false, level, read_only });
            }
            return Ok(Stmt::Noop {
                kind: "SET TRANSACTION".to_string(),
            });
        }
        // Trigger body: `SET NEW.col = expr`
        if let (Some(Tok::Word(w)), Some(Tok::Sym(dot))) =
            (self.peek().cloned(), self.peek_at(1).cloned())
        {
            if dot == "." && w.eq_ignore_ascii_case("NEW") {
                self.pos += 2;
                let col = self.ident()?;
                if !self.eat_sym("=") && !self.eat_sym(":=") {
                    return Err(self.syntax_near("="));
                }
                let expr = self.parse_expr()?;
                self.drain();
                return Ok(Stmt::SetNew { column: col, expr });
            }
        }
        // `SET @user_var = expr`
        if let Some(Tok::Word(w)) = self.peek().cloned() {
            if w.starts_with('@') && !w.starts_with("@@") {
                self.advance();
                let name = w.trim_start_matches('@').to_ascii_lowercase();
                if !self.eat_sym("=") && !self.eat_sym(":=") {
                    self.drain();
                    return Ok(Stmt::Noop {
                        kind: "SET".to_string(),
                    });
                }
                if self.is_word("DEFAULT") {
                    return Err(MysqlError::new(
                        1067,
                        "42000",
                        "User variables cannot be set to DEFAULT",
                    ));
                }
                let expr = self.parse_expr()?;
                if self.eat_sym(",") {
                    let mut items = vec![(format!("@{}", name), expr)];
                    loop {
                        let raw = match self.advance() {
                            Some(Tok::Word(w)) => w,
                            Some(Tok::QuotedIdent(q)) => q,
                            _ => return Err(self.syntax_near("a variable name")),
                        };
                        if !self.eat_sym("=") && !self.eat_sym(":=") {
                            return Err(self.syntax_near("="));
                        }
                        let v = self.parse_set_value()?;
                        items.push((raw.to_ascii_lowercase(), v));
                        if self.eat_sym(",") {
                            continue;
                        }
                        break;
                    }
                    self.drain();
                    return Ok(Stmt::SetMultiple { items });
                }
                self.drain();
                return Ok(Stmt::SetUserVar { name, expr });
            }
        }

        let global_scope = self.eat_word("GLOBAL");
        let scoped = global_scope || self.eat_any_word(&["SESSION", "LOCAL"]);
        if scoped {
            if let Some(Tok::Word(w)) = self.peek().cloned() {
                if w.starts_with('@') {
                    return Err(self.syntax_near("a system variable name"));
                }
            }
        }

        let mut name: Option<String> = None;
        let mut is_system = scoped || !self.routine_mode;
        match self.peek().cloned() {
            Some(Tok::Word(ref w)) if w.starts_with("@@") => {
                is_system = true;
                let mut full = w.to_ascii_lowercase();
                self.advance();
                while self.at_sym(".") {
                    self.advance();
                    match self.advance() {
                        Some(Tok::Word(x)) => {
                            full.push('.');
                            full.push_str(&x.to_ascii_lowercase());
                        }
                        Some(Tok::QuotedIdent(q)) => {
                            full.push('.');
                            full.push_str(&q.to_ascii_lowercase());
                        }
                        _ => break,
                    }
                }
                if scoped || full.trim_start_matches("@@").contains('@') {
                    return Err(self.syntax_near("a system variable name"));
                }
                let mut trimmed = full.trim_start_matches("@@").to_string();
                for prefix in ["session.", "global.", "local."] {
                    if let Some(rest) = trimmed.strip_prefix(prefix) {
                        trimmed = rest.to_string();
                        break;
                    }
                }
                name = Some(trimmed);
            }
            Some(Tok::Word(w)) => {
                self.advance();
                name = Some(w.to_ascii_lowercase());
            }
            _ => {}
        }

        if global_scope && name.as_deref() == Some("require_row_format") {
            return Err(MysqlError::new(1228, "HY000", "Variable 'require_row_format' is a SESSION variable"));
        }
        if !global_scope && name.as_deref() == Some("default_password_lifetime") {
            return Err(MysqlError::new(1229, "HY000", "Variable 'default_password_lifetime' is a GLOBAL variable"));
        }
        if !global_scope
            && (scoped || name.as_deref() == Some("innodb_adaptive_hash_index"))
            && matches!(
                name.as_deref(),
                Some("innodb_autoinc_lock_mode") | Some("innodb_adaptive_hash_index")
            )
        {
            return Err(MysqlError::new(
                1229,
                "HY000",
                format!("Variable '{}' is a GLOBAL variable", name.as_deref().unwrap_or("")),
            ));
        }
        if name.as_deref() == Some("autocommit") {
            if !self.eat_sym("=") {
                self.eat_sym(":=");
            }
            let on = match self.peek().cloned() {
                Some(Tok::Num(ref v)) if v == "0" => {
                    self.advance();
                    false
                }
                Some(Tok::Num(ref v)) if v == "1" => {
                    self.advance();
                    true
                }
                Some(Tok::Word(ref w))
                    if w.eq_ignore_ascii_case("ON") || w.eq_ignore_ascii_case("TRUE") =>
                {
                    self.advance();
                    true
                }
                Some(Tok::Word(ref w))
                    if w.eq_ignore_ascii_case("OFF") || w.eq_ignore_ascii_case("FALSE") =>
                {
                    self.advance();
                    false
                }
                _ => {
                    self.drain();
                    return Ok(Stmt::Noop {
                        kind: "SET autocommit".to_string(),
                    });
                }
            };
            if self.at_sym(",") {
                return self.parse_set_system_rest(
                    "autocommit".to_string(),
                    Expr::Lit(Value::Int(on as i64)),
                );
            }
            self.drain();
            return Ok(Stmt::SetAutocommit(on));
        }

        if matches!(
            name.as_deref(),
            Some("sql_mode")
                | Some("innodb_lock_wait_timeout")
                | Some("transaction_isolation")
                | Some("tx_isolation")
        ) {
            let var_name = name.clone().unwrap_or_default();
            if !self.eat_sym("=") && !self.eat_sym(":=") {
                self.drain();
                return Ok(Stmt::Noop {
                    kind: format!("SET {}", var_name),
                });
            }
            if var_name == "transaction_isolation" || var_name == "tx_isolation" {
                let level = if self.is_word("DEFAULT") {
                    self.advance();
                    "REPEATABLE-READ".to_string()
                } else if let Some(Tok::Str(s)) = self.peek().cloned() {
                    self.advance();
                    IsolationLevel::from_mysql(&s)
                        .map(|l| l.as_mysql().to_string())
                        .ok_or_else(|| {
                            MysqlError::new(
                                1231,
                                "42000",
                                format!(
                                    "Variable 'transaction_isolation' can't be set to the value of '{}'",
                                    s
                                ),
                            )
                        })?
                } else if let Some(Tok::Word(w)) = self.peek().cloned() {
                    self.advance();
                    IsolationLevel::from_mysql(&w)
                        .map(|l| l.as_mysql().to_string())
                        .ok_or_else(|| {
                            MysqlError::new(
                                1231,
                                "42000",
                                format!(
                                    "Variable 'transaction_isolation' can't be set to the value of '{}'",
                                    w
                                ),
                            )
                        })?
                } else {
                    return Err(self.syntax_near("isolation level"));
                };
                self.drain();
                return Ok(Stmt::SetIsolation {
                    global: global_scope,
                    level,
                });
            }
            let value = if self.is_word("DEFAULT") {
                self.advance();
                if var_name == "sql_mode" {
                    Expr::Lit(Value::Str("ONLY_FULL_GROUP_BY".to_string()))
                } else {
                    Expr::Lit(Value::Int(50))
                }
            } else {
                self.parse_expr()?
            };
            if self.at_sym(",") {
                return self.parse_set_system_rest(var_name, value);
            }
            self.drain();
            return Ok(Stmt::SetSystemVar {
                name: var_name,
                value,
            });
        }

        if is_system {
            let var_name = name.clone().unwrap_or_default();
            if !self.eat_sym("=") && !self.eat_sym(":=") {
                self.drain();
                return Ok(Stmt::Noop {
                    kind: format!("SET {}", var_name),
                });
            }
            let value = self.parse_set_value()?;
            if self.at_sym(",") {
                return self.parse_set_system_rest(var_name, value);
            }
            self.drain();
            return Ok(Stmt::SetSystemVar {
                name: var_name,
                value,
            });
        }

        if self.eat_sym("=") || self.eat_sym(":=") {
            let expr = self.parse_expr()?;
            self.drain();
            return Ok(Stmt::SetLocal {
                name: name.unwrap_or_default(),
                expr,
            });
        }

        self.drain();
        Ok(Stmt::Noop {
            kind: "SET".to_string(),
        })
    }

    fn parse_set_value(&mut self) -> SqlResult<Expr> {
        if self.is_word("DEFAULT") {
            self.advance();
            return Ok(Expr::Lit(Value::Null));
        }
        if self.eat_word("ON") || self.eat_word("TRUE") {
            return Ok(Expr::Lit(Value::Int(1)));
        }
        if self.eat_word("OFF") || self.eat_word("FALSE") {
            return Ok(Expr::Lit(Value::Int(0)));
        }
        if let Some(Tok::Word(w)) = self.peek().cloned() {
            let up = w.to_ascii_uppercase();
            if !w.starts_with('@')
                && !matches!(up.as_str(), "NULL" | "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME")
            {
                let is_end = self.peek_at(1).is_none()
                    || matches!(self.peek_at(1), Some(Tok::Sym(s)) if s == "," || s == ";");
                if is_end {
                    self.advance();
                    return Ok(Expr::Lit(Value::Str(w)));
                }
            }
        }
        self.parse_expr()
    }

    fn parse_set_system_rest(&mut self, first_name: String, first_value: Expr) -> SqlResult<Stmt> {
        let mut items = vec![(first_name, first_value)];
        while self.eat_sym(",") {
            let mut raw = match self.advance() {
                Some(Tok::Word(w)) => w,
                Some(Tok::QuotedIdent(q)) => q,
                _ => return Err(self.syntax_near("a variable name")),
            };
            while self.at_sym(".") {
                self.advance();
                let part = match self.advance() {
                    Some(Tok::Word(w)) => w,
                    Some(Tok::QuotedIdent(q)) => q,
                    _ => return Err(self.syntax_near("a variable name")),
                };
                raw.push('.');
                raw.push_str(&part);
            }
            if !self.eat_sym("=") && !self.eat_sym(":=") {
                return Err(self.syntax_near("="));
            }
            let val = self.parse_set_value()?;
            items.push((raw.to_ascii_lowercase(), val));
        }
        self.drain();
        if items.len() == 1 {
            let (n, v) = items.pop().unwrap();
            Ok(Stmt::SetSystemVar { name: n, value: v })
        } else {
            Ok(Stmt::SetMultiple { items })
        }
    }

    fn parse_show(&mut self) -> SqlResult<Stmt> {
        let full = self.eat_word("FULL");
        self.eat_any_word(&["EXTENDED", "GLOBAL", "SESSION", "LOCAL", "STORAGE"]);
        if self.is_word("TABLE")
            && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("STATUS"))
        {
            self.advance();
            self.advance();
            let db = if self.eat_word("FROM") || self.eat_word("IN") {
                Some(self.parse_column_name()?)
            } else {
                None
            };
            let like = if self.eat_word("LIKE") {
                Some(self.parse_string_literal()?)
            } else {
                None
            };
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            return Ok(Stmt::ShowTableStatus { db, like, filter });
        }
        if self.eat_word("PLUGINS") {
            return Ok(Stmt::ShowPlugins);
        }
        if (self.is_word("FUNCTION") || self.is_word("PROCEDURE"))
            && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("STATUS"))
        {
            let kind = match self.advance() {
                Some(Tok::Word(w)) => w.to_ascii_uppercase(),
                _ => "FUNCTION".to_string(),
            };
            self.advance();
            let like = if self.eat_word("LIKE") {
                Some(self.parse_string_literal()?)
            } else {
                None
            };
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            return Ok(Stmt::ShowRoutineStatus { kind, like, filter });
        }
        if self.eat_word("TABLES") {
            let db = if self.eat_word("FROM") || self.eat_word("IN") {
                Some(self.parse_column_name()?)
            } else {
                None
            };
            let like = if self.eat_word("LIKE") {
                Some(self.parse_string_literal()?)
            } else {
                None
            };
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            Ok(Stmt::ShowTables { db, like, full, filter })
        } else if self.eat_word("DATABASES") || self.eat_word("SCHEMAS") {
            if self.eat_word("LIKE") {
                self.parse_string_literal()?;
            }
            Ok(Stmt::ShowDatabases)
        } else if self.eat_word("WARNINGS") || self.eat_word("ERRORS") {
            if self.eat_word("LIMIT") {
                self.parse_u64()?;
            }
            Ok(Stmt::ShowWarnings)
        } else if self.eat_word("STATUS") {
            let like = if self.eat_word("LIKE") {
                Some(self.parse_string_literal()?)
            } else {
                None
            };
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            Ok(Stmt::ShowStatus { like, filter })
        } else if self.eat_word("INDEX") || self.eat_word("INDEXES") || self.eat_word("KEYS") {
            if !self.eat_word("FROM") && !self.eat_word("IN") {
                return Err(self.syntax_near("FROM"));
            }
            let name = self.parse_column_name()?;
            let mut db = None;
            if self.eat_word("FROM") || self.eat_word("IN") {
                db = Some(self.ident()?);
            }
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            Ok(Stmt::ShowIndex { name, db, filter })
        } else if self.eat_word("VARIABLES") {
            let like = if self.eat_word("LIKE") {
                Some(self.parse_string_literal()?)
            } else {
                None
            };
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            Ok(Stmt::ShowVariables { like, filter })
        } else if self.eat_word("COLUMNS") || self.eat_word("FIELDS") {
            if !self.eat_word("FROM") && !self.eat_word("IN") {
                return Err(self.syntax_near("FROM"));
            }
            let name = self.parse_column_name()?;
            let mut db = None;
            if self.eat_word("FROM") || self.eat_word("IN") {
                db = Some(self.ident()?);
            }
            let like = if self.eat_word("LIKE") {
                Some(self.parse_string_literal()?)
            } else {
                None
            };
            let filter = if self.eat_word("WHERE") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            Ok(Stmt::Describe { name, full, db, like, filter })
        } else if self.eat_word("CREATE") {
            if self.eat_word("VIEW") {
                Ok(Stmt::ShowCreateView {
                    name: self.parse_column_name()?,
                })
            } else if self.eat_word("DATABASE") || self.eat_word("SCHEMA") {
                let _ = self.eat_word("IF");
                let name = self.parse_column_name()?;
                Ok(Stmt::ShowCreateDatabase { name })
            } else {
                self.expect_word("TABLE")?;
                Ok(Stmt::ShowCreateTable {
                    name: self.parse_column_name()?,
                })
            }
        } else if self.eat_word("PROCESSLIST") {
            Ok(Stmt::ShowWarnings)
        } else if self.eat_word("GRANTS") {
            let mut user = None;
            let mut host = None;
            if self.eat_word("FOR") {
                let (u, h) = self.parse_account_name()?;
                user = Some(u);
                host = Some(h);
            }
            self.drain();
            Ok(Stmt::ShowGrants { user, host })
        } else if self.eat_word("ENGINES")
            || self.eat_word("CHARSET")
            || self.eat_word("COLLATION")
        {
            Err(MysqlError::new(
                1235,
                "42000",
                "this SHOW variant is not supported by yasql",
            ))
        } else {
            Err(self.syntax_near("TABLES / DATABASES / VARIABLES / COLUMNS / CREATE TABLE"))
        }
    }

    // -- expressions -------------------------------------------------------

    fn parse_expr(&mut self) -> SqlResult<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> SqlResult<Expr> {
        let mut left = self.parse_and()?;
        loop {
            if self.eat_word("OR") || self.eat_sym("||") {
                let right = self.parse_and()?;
                left = Expr::Bin(Box::new(left), BinOp::Or, Box::new(right));
            } else if self.eat_word("XOR") {
                let right = self.parse_and()?;
                left = Expr::Func("__XOR".to_string(), vec![left, right]);
            } else if self.eat_sym("|") {
                let right = self.parse_and()?;
                left = Expr::Func("__BIT_OR".to_string(), vec![left, right]);
            } else if self.eat_sym("^") {
                let right = self.parse_and()?;
                left = Expr::Func("__BIT_XOR".to_string(), vec![left, right]);
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_and(&mut self) -> SqlResult<Expr> {
        let mut left = self.parse_not()?;
        loop {
            if self.eat_word("AND") || self.eat_sym("&&") {
                let right = self.parse_not()?;
                left = Expr::Bin(Box::new(left), BinOp::And, Box::new(right));
            } else if self.eat_sym("&") {
                let right = self.parse_not()?;
                left = Expr::Func("__BIT_AND".to_string(), vec![left, right]);
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_not(&mut self) -> SqlResult<Expr> {
        if self.eat_word("NOT") {
            let inner = self.parse_not()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_cmp()
    }

    fn parse_cmp(&mut self) -> SqlResult<Expr> {
        let mut left = self.parse_add()?;
        loop {
            if self.eat_sym("<=>") {
                let right = self.parse_add()?;
                left = Expr::Func("__NULLSAFE_EQ".to_string(), vec![left, right]);
            } else if self.eat_sym("=") || self.eat_sym("==") {
                let right = self.parse_add()?;
                left = Expr::Bin(Box::new(left), BinOp::Eq, Box::new(right));
            } else if self.eat_sym("<>") || self.eat_sym("!=") {
                let right = self.parse_add()?;
                left = Expr::Bin(Box::new(left), BinOp::Ne, Box::new(right));
            } else if self.eat_sym("<=") {
                let right = self.parse_add()?;
                left = Expr::Bin(Box::new(left), BinOp::Le, Box::new(right));
            } else if self.eat_sym(">=") {
                let right = self.parse_add()?;
                left = Expr::Bin(Box::new(left), BinOp::Ge, Box::new(right));
            } else if self.eat_sym("<") {
                let right = self.parse_add()?;
                left = Expr::Bin(Box::new(left), BinOp::Lt, Box::new(right));
            } else if self.eat_sym(">") {
                let right = self.parse_add()?;
                left = Expr::Bin(Box::new(left), BinOp::Gt, Box::new(right));
            } else if self.is_word("IS") {
                self.advance();
                let negated = self.eat_word("NOT");
                if self.eat_word("NULL") {
                    left = Expr::IsNull(Box::new(left), negated);
                } else if self.eat_word("TRUE") {
                    let cmp = Expr::Bin(
                        Box::new(left.clone()),
                        BinOp::Eq,
                        Box::new(Expr::Lit(Value::Int(1))),
                    );
                    left = if negated { Expr::Not(Box::new(cmp)) } else { cmp };
                } else if self.eat_word("FALSE") {
                    let cmp = Expr::Bin(
                        Box::new(left.clone()),
                        BinOp::Eq,
                        Box::new(Expr::Lit(Value::Int(0))),
                    );
                    left = if negated { Expr::Not(Box::new(cmp)) } else { cmp };
                } else {
                    return Err(self.syntax_near("NULL / TRUE / FALSE"));
                }
            } else if self.is_word("LIKE") {
                self.advance();
                let pat = self.parse_add()?;
                if self.eat_word("ESCAPE") {
                    let esc = self.parse_add()?;
                    left = Expr::Func(
                        "LIKE_ESCAPE".to_string(),
                        vec![
                            left,
                            pat,
                            esc,
                            Expr::Lit(Value::Int(0)),
                        ],
                    );
                } else {
                    left = Expr::Like(Box::new(left), Box::new(pat), false);
                }
            } else if self.is_word("IN") {
                self.advance();
                left = self.parse_in_tail(left, false)?;
            } else if self.is_word("BETWEEN") {
                self.advance();
                left = self.parse_between_tail(left, false)?;
            } else if self.is_word("NOT")
                && self
                    .peek_at(1)
                    .map(|t| {
                        tok_is_word(t, "LIKE") || tok_is_word(t, "IN") || tok_is_word(t, "BETWEEN")
                    })
                    .unwrap_or(false)
            {
                self.advance();
                if self.eat_word("LIKE") {
                    let pat = self.parse_add()?;
                    if self.eat_word("ESCAPE") {
                        let esc = self.parse_add()?;
                        left = Expr::Func(
                            "LIKE_ESCAPE".to_string(),
                            vec![
                                left,
                                pat,
                                esc,
                                Expr::Lit(Value::Int(1)),
                            ],
                        );
                    } else {
                        left = Expr::Like(Box::new(left), Box::new(pat), true);
                    }
                } else if self.eat_word("IN") {
                    left = self.parse_in_tail(left, true)?;
                } else {
                    self.expect_word("BETWEEN")?;
                    left = self.parse_between_tail(left, true)?;
                }
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_in_tail(&mut self, left: Expr, negated: bool) -> SqlResult<Expr> {
        self.expect_sym("(")?;
        if self.is_word("SELECT") {
            let sub = self.parse_select()?;
            self.expect_sym(")")?;
            return Ok(Expr::InSubquery {
                lhs: Box::new(left),
                sub: Box::new(sub),
                negated,
            });
        }
        let mut list = Vec::new();
        loop {
            if self.eat_sym(")") {
                break;
            }
            list.push(self.parse_expr()?);
            if self.eat_sym(",") {
                continue;
            }
            self.expect_sym(")")?;
            break;
        }
        Ok(Expr::In(Box::new(left), list, negated))
    }

    fn parse_between_tail(&mut self, left: Expr, negated: bool) -> SqlResult<Expr> {
        let lo = self.parse_add()?;
        self.expect_word("AND")?;
        let hi = self.parse_add()?;
        Ok(Expr::Between(
            Box::new(left),
            Box::new(lo),
            Box::new(hi),
            negated,
        ))
    }

    fn parse_add(&mut self) -> SqlResult<Expr> {
        let mut left = self.parse_mul()?;
        loop {
            if self.eat_sym("+") {
                let right = self.parse_mul()?;
                left = Expr::Bin(Box::new(left), BinOp::Add, Box::new(right));
            } else if self.eat_sym("-") {
                let right = self.parse_mul()?;
                left = Expr::Bin(Box::new(left), BinOp::Sub, Box::new(right));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_mul(&mut self) -> SqlResult<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            if self.eat_sym("*") {
                let right = self.parse_unary()?;
                left = Expr::Bin(Box::new(left), BinOp::Mul, Box::new(right));
            } else if self.eat_sym("/") {
                let right = self.parse_unary()?;
                left = Expr::Bin(Box::new(left), BinOp::Div, Box::new(right));
            } else if self.eat_sym("%") || self.eat_word("MOD") {
                let right = self.parse_unary()?;
                left = Expr::Bin(Box::new(left), BinOp::Mod, Box::new(right));
            } else if self.eat_word("DIV") {
                let right = self.parse_unary()?;
                left = Expr::Func("__INT_DIV".to_string(), vec![left, right]);
            } else if self.eat_sym("<<") {
                let right = self.parse_unary()?;
                left = Expr::Func("__SHL".to_string(), vec![left, right]);
            } else if self.eat_sym(">>") {
                let right = self.parse_unary()?;
                left = Expr::Func("__SHR".to_string(), vec![left, right]);
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_unary(&mut self) -> SqlResult<Expr> {
        if self.eat_sym("-") {
            let inner = self.parse_unary()?;
            return Ok(Expr::Neg(Box::new(inner)));
        }
        if self.eat_sym("+") {
            return self.parse_unary();
        }
        if self.eat_sym("!") {
            let inner = self.parse_unary()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        if self.eat_sym("~") {
            let inner = self.parse_unary()?;
            return Ok(Expr::Func("__BIT_NOT".to_string(), vec![inner]));
        }
        if self.eat_word("BINARY") {
            let inner = self.parse_unary()?;
            return Ok(Expr::Func("__BINARY".to_string(), vec![inner]));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> SqlResult<Expr> {
        match self.advance() {
            Some(Tok::Num(n)) => Ok(Expr::Lit(number_value(&n))),
            Some(Tok::Str(s)) => Ok(Expr::Lit(Value::Str(s))),
            Some(Tok::QuotedIdent(q)) => {
                let mut full = q;
                while self.at_sym(".") {
                    if matches!(self.peek_at(1), Some(Tok::Sym(s)) if s == "*") {
                        break;
                    }
                    self.advance();
                    let part = match self.advance() {
                        Some(Tok::Word(x)) => x,
                        Some(Tok::QuotedIdent(q)) => q,
                        _ => return Err(self.syntax_near("an identifier")),
                    };
                    full.push('.');
                    full.push_str(&part);
                }
                Ok(Expr::Col(full))
            }
            Some(Tok::Placeholder) => {
                let index = self.params;
                self.params += 1;
                Ok(Expr::Param(index))
            }
            Some(Tok::Sym(s)) if s == ":" => {
                if matches!(self.peek(), Some(Tok::Word(_)) | Some(Tok::QuotedIdent(_))) {
                    self.advance();
                    let index = self.params;
                    self.params += 1;
                    return Ok(Expr::Param(index));
                }
                Err(self.syntax_near("a bind variable name"))
            }
            Some(Tok::Sym(s)) if s == "(" => {
                if self.is_word("SELECT") || self.is_word("WITH") {
                    let sub = self.parse_select()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Subquery(Box::new(sub)));
                }
                let e = self.parse_expr()?;
                if self.eat_sym(",") {
                    let mut items = vec![e];
                    loop {
                        items.push(self.parse_expr()?);
                        if self.eat_sym(",") {
                            continue;
                        }
                        break;
                    }
                    self.expect_sym(")")?;
                    return Ok(Expr::Row(items));
                }
                self.expect_sym(")")?;
                Ok(e)
            }
            Some(Tok::Word(w)) => {
                if (w.starts_with("0x") || w.starts_with("0X")) && w.len() > 2 {
                    if let Some(bytes) = decode_hex(&w[2..]) {
                        return Ok(Expr::Lit(Value::Bytes(bytes)));
                    }
                }
                if w.eq_ignore_ascii_case("X") {
                    if let Some(Tok::Str(hex)) = self.peek().cloned() {
                        self.advance();
                        if let Some(bytes) = decode_hex(&hex) {
                            return Ok(Expr::Lit(Value::Bytes(bytes)));
                        }
                    }
                }
                if w.starts_with('_') && w.len() > 1 {
                    if let Some(Tok::Str(s)) = self.peek().cloned() {
                        self.advance();
                        if w.eq_ignore_ascii_case("_binary") {
                            return Ok(Expr::Lit(Value::Bytes(
                                crate::types::encode_blob_string(&s),
                            )));
                        }
                        return Ok(Expr::Lit(Value::Str(s)));
                    }
                    if let Some(Tok::Word(h)) = self.peek().cloned() {
                        if (h.starts_with("0x") || h.starts_with("0X")) && h.len() > 2 {
                            self.advance();
                            if let Some(bytes) = decode_hex(&h[2..]) {
                                return Ok(Expr::Lit(Value::Bytes(bytes)));
                            }
                        }
                    }
                }
                if w.eq_ignore_ascii_case("CASE") {
                    let operand = if self.is_word("WHEN") {
                        None
                    } else {
                        Some(Box::new(self.parse_expr()?))
                    };
                    let mut whens = Vec::new();
                    while self.eat_word("WHEN") {
                        let cond = self.parse_expr()?;
                        self.expect_word("THEN")?;
                        let value = self.parse_expr()?;
                        whens.push((cond, value));
                    }
                    let default = if self.eat_word("ELSE") {
                        Some(Box::new(self.parse_expr()?))
                    } else {
                        None
                    };
                    self.expect_word("END")?;
                    return Ok(Expr::Case {
                        operand,
                        whens,
                        default,
                    });
                }
                if w.eq_ignore_ascii_case("INTERVAL") {
                    let amount = self.parse_add()?;
                    let unit = match self.advance() {
                        Some(Tok::Word(u)) => u.to_ascii_uppercase(),
                        _ => return Err(self.syntax_near("an interval unit")),
                    };
                    return Ok(Expr::Func(
                        "INTERVAL".to_string(),
                        vec![amount, Expr::Lit(crate::types::Value::Str(unit))],
                    ));
                }
                if w.eq_ignore_ascii_case("CAST") && self.at_sym("(") {
                    self.advance();
                    let inner = self.parse_expr()?;
                    self.expect_word("AS")?;
                    if self.is_word("TIME") {
                        self.advance();
                        let fsp = if self.eat_sym("(") {
                            let n = self.parse_u64()?;
                            if n > 6 {
                                return Err(MysqlError::new(
                                    1426,
                                    "42000",
                                    format!("Too-big precision {} specified. Maximum is 6.", n),
                                ));
                            }
                            self.expect_sym(")")?;
                            n
                        } else {
                            0
                        };
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CAST_TIME_FSP".to_string(),
                            vec![inner, Expr::Lit(Value::Int(fsp as i64))],
                        ));
                    }
                    if self.is_word("BINARY") || self.is_word("VARBINARY") {
                        self.advance();
                        let n: i64 = if self.eat_sym("(") {
                            let n = self.parse_u64()?;
                            self.expect_sym(")")?;
                            n as i64
                        } else {
                            -1
                        };
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CAST_BINARY_LEN".to_string(),
                            vec![inner, Expr::Lit(Value::Int(n))],
                        ));
                    }
                    if self.eat_word("UNSIGNED") {
                        self.eat_word("INTEGER");
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CAST_UNSIGNED".to_string(),
                            vec![inner],
                        ));
                    }
                    let ty = self.parse_cast_type()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Cast(Box::new(inner), ty));
                }
                if w.eq_ignore_ascii_case("CONVERT") && self.at_sym("(") {
                    self.advance();
                    let inner = self.parse_expr()?;
                    if self.eat_word("USING") {
                        let _charset = self.ident()?;
                        self.expect_sym(")")?;
                        return Ok(Expr::Cast(Box::new(inner), DataType::VarChar(65535)));
                    }
                    self.expect_sym(",")?;
                    if self.is_word("TIME") {
                        self.advance();
                        let fsp = if self.eat_sym("(") {
                            let n = self.parse_u64()?;
                            if n > 6 {
                                return Err(MysqlError::new(
                                    1426,
                                    "42000",
                                    format!("Too-big precision {} specified. Maximum is 6.", n),
                                ));
                            }
                            self.expect_sym(")")?;
                            n
                        } else {
                            0
                        };
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CAST_TIME_FSP".to_string(),
                            vec![inner, Expr::Lit(Value::Int(fsp as i64))],
                        ));
                    }
                    if self.is_word("BINARY") || self.is_word("VARBINARY") {
                        self.advance();
                        let n: i64 = if self.eat_sym("(") {
                            let n = self.parse_u64()?;
                            self.expect_sym(")")?;
                            n as i64
                        } else {
                            -1
                        };
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CAST_BINARY_LEN".to_string(),
                            vec![inner, Expr::Lit(Value::Int(n))],
                        ));
                    }
                    if self.eat_word("UNSIGNED") {
                        self.eat_word("INTEGER");
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CAST_UNSIGNED".to_string(),
                            vec![inner],
                        ));
                    }
                    let ty = self.parse_cast_type()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Cast(Box::new(inner), ty));
                }
                if w.eq_ignore_ascii_case("TRIM") && self.at_sym("(") {
                    self.advance();
                    let mode = if self.eat_word("BOTH") {
                        "BOTH"
                    } else if self.eat_word("LEADING") {
                        "LEADING"
                    } else if self.eat_word("TRAILING") {
                        "TRAILING"
                    } else {
                        ""
                    };
                    if !mode.is_empty() {
                        if self.eat_word("FROM") {
                            let s = self.parse_expr()?;
                            self.expect_sym(")")?;
                            return Ok(Expr::Func(
                                "TRIM_EXT".to_string(),
                                vec![
                                    Expr::Lit(Value::Str("BOTH".to_string())),
                                    Expr::Lit(Value::Str(" ".to_string())),
                                    s,
                                ],
                            ));
                        }
                        let rem = self.parse_expr()?;
                        self.expect_word("FROM")?;
                        let s = self.parse_expr()?;
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "TRIM_EXT".to_string(),
                            vec![Expr::Lit(Value::Str(mode.to_string())), rem, s],
                        ));
                    }
                    let first = self.parse_expr()?;
                    if self.eat_word("FROM") {
                        let s = self.parse_expr()?;
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "TRIM_EXT".to_string(),
                            vec![
                                Expr::Lit(Value::Str("BOTH".to_string())),
                                first,
                                s,
                            ],
                        ));
                    }
                    self.expect_sym(")")?;
                    let func = Expr::Func("TRIM".to_string(), vec![first]);
                    if self.eat_word("OVER") {
                        return self.parse_window_spec(func);
                    }
                    return Ok(func);
                }
                if w.eq_ignore_ascii_case("TIMESTAMPDIFF") && self.at_sym("(") {
                    self.advance();
                    let unit = match self.advance() {
                        Some(Tok::Word(u)) => u.to_ascii_uppercase(),
                        _ => return Err(self.syntax_near("an interval unit")),
                    };
                    self.expect_sym(",")?;
                    let a = self.parse_expr()?;
                    self.expect_sym(",")?;
                    let b = self.parse_expr()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Func(
                        "TIMESTAMPDIFF".to_string(),
                        vec![Expr::Lit(Value::Str(unit)), a, b],
                    ));
                }
                if w.eq_ignore_ascii_case("TIMESTAMPADD") && self.at_sym("(") {
                    self.advance();
                    let unit = match self.advance() {
                        Some(Tok::Word(u)) => u.to_ascii_uppercase(),
                        _ => return Err(self.syntax_near("an interval unit")),
                    };
                    self.expect_sym(",")?;
                    let n = self.parse_expr()?;
                    self.expect_sym(",")?;
                    let d = self.parse_expr()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Func(
                        "TIMESTAMPADD".to_string(),
                        vec![Expr::Lit(Value::Str(unit)), n, d],
                    ));
                }
                if w.eq_ignore_ascii_case("EXTRACT") && self.at_sym("(") {
                    self.advance();
                    let unit = match self.advance() {
                        Some(Tok::Word(u)) => u.to_ascii_uppercase(),
                        _ => return Err(self.syntax_near("an interval unit")),
                    };
                    self.expect_word("FROM")?;
                    let inner = self.parse_expr()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Func(
                        "EXTRACT".to_string(),
                        vec![Expr::Lit(Value::Str(unit)), inner],
                    ));
                }
                if self.at_sym("{") {
                    // ODBC escape syntax not supported
                }
                if (w.eq_ignore_ascii_case("DATE")
                    || w.eq_ignore_ascii_case("TIME")
                    || w.eq_ignore_ascii_case("TIMESTAMP"))
                    && matches!(self.peek(), Some(Tok::Str(_)))
                {
                    if let Some(Tok::Str(s)) = self.advance() {
                        return Ok(Expr::Func(
                            w.to_ascii_uppercase(),
                            vec![Expr::Lit(Value::Str(s))],
                        ));
                    }
                }
                if w.eq_ignore_ascii_case("NULL") {
                    return Ok(Expr::Lit(Value::Null));
                }
                if w.eq_ignore_ascii_case("TRUE") {
                    return Ok(Expr::Lit(Value::Int(1)));
                }
                if w.eq_ignore_ascii_case("FALSE") {
                    return Ok(Expr::Lit(Value::Int(0)));
                }
                if w.starts_with("@@") {
                    // system variables may be dotted: @@session.sql_mode
                    let mut raw = w;
                    while self.at_sym(".") {
                        self.advance();
                        let part = match self.advance() {
                            Some(Tok::Word(x)) => x,
                            Some(Tok::QuotedIdent(q)) => q,
                            _ => return Err(self.syntax_near("a variable name")),
                        };
                        raw.push('.');
                        raw.push_str(&part);
                    }
                    return Ok(Expr::Func(raw, Vec::new()));
                }
                if w.starts_with('@') {
                    return Ok(Expr::UserVar(
                        w.trim_start_matches('@').to_ascii_lowercase(),
                    ));
                }
                let bare_fn = match w.to_ascii_uppercase().as_str() {
                    "CURRENT_USER" => Some("CURRENT_USER"),
                    "CURRENT_DATE" => Some("CURRENT_DATE"),
                    "CURRENT_TIME" => Some("CURRENT_TIME"),
                    "CURRENT_TIMESTAMP" => Some("CURRENT_TIMESTAMP"),
                    "LOCALTIME" => Some("LOCALTIME"),
                    "LOCALTIMESTAMP" => Some("LOCALTIMESTAMP"),
                    "CURRENT_SCHEMA" => Some("CURRENT_SCHEMA"),
                    _ => None,
                };
                if let Some(fname) = bare_fn {
                    if !self.at_sym("(") {
                        return Ok(Expr::Func(fname.to_string(), Vec::new()));
                    }
                }
                // EXISTS (SELECT ...) is an operator, not a function call
                if w.eq_ignore_ascii_case("EXISTS") && self.at_sym("(") {
                    self.advance();
                    let sub = self.parse_select()?;
                    self.expect_sym(")")?;
                    return Ok(Expr::Func(
                        "EXISTS".to_string(),
                        vec![Expr::Subquery(Box::new(sub))],
                    ));
                }

                if w.eq_ignore_ascii_case("GROUP_CONCAT") && self.at_sym("(") {
                    self.advance();
                    let mut gargs: Vec<Expr> = Vec::new();
                    if self.eat_word("DISTINCT") {
                        gargs.push(Expr::Func("__GC_DISTINCT".to_string(), Vec::new()));
                    }
                    loop {
                        if self.is_word("ORDER") || self.is_word("SEPARATOR") || self.at_sym(")") {
                            break;
                        }
                        gargs.push(self.parse_expr()?);
                        if self.eat_sym(",") {
                            continue;
                        }
                        break;
                    }
                    if self.eat_word("ORDER") {
                        self.expect_word("BY")?;
                        let mut items = Vec::new();
                        loop {
                            let e = self.parse_expr()?;
                            let asc = if self.eat_word("ASC") {
                                true
                            } else {
                                !self.eat_word("DESC")
                            };
                            items.push(Expr::Func(
                                "__GC_ORD_ITEM".to_string(),
                                vec![e, Expr::Lit(Value::Int(asc as i64))],
                            ));
                            if self.eat_sym(",") {
                                continue;
                            }
                            break;
                        }
                        gargs.push(Expr::Func("__GC_ORDER".to_string(), items));
                    }
                    if self.eat_word("SEPARATOR") {
                        let sep = self.parse_string_literal()?;
                        gargs.push(Expr::Func(
                            "__GC_SEP".to_string(),
                            vec![Expr::Lit(Value::Str(sep))],
                        ));
                    }
                    self.expect_sym(")")?;
                    let func = Expr::Func("GROUP_CONCAT".to_string(), gargs);
                    if self.eat_word("OVER") {
                        return self.parse_window_spec(func);
                    }
                    return Ok(func);
                }
                if (w.eq_ignore_ascii_case("CHAR") || w.eq_ignore_ascii_case("CHARSET")) && self.at_sym("(") {
                    self.advance();
                    let mut args = Vec::new();
                    if !self.at_sym(")") {
                        loop {
                            args.push(self.parse_expr()?);
                            if self.eat_sym(",") {
                                continue;
                            }
                            break;
                        }
                    }
                    if self.eat_word("USING") {
                        let _ = self.ident()?;
                        if self.eat_sym(",") {
                            while !self.at_sym(")") && !self.at_end() {
                                args.push(self.parse_expr()?);
                                if !self.eat_sym(",") {
                                    break;
                                }
                            }
                        }
                    }
                    self.expect_sym(")")?;
                    let func = Expr::Func(w.to_ascii_uppercase(), args);
                    if self.eat_word("OVER") {
                        return self.parse_window_spec(func);
                    }
                    return Ok(func);
                }
                if (w.eq_ignore_ascii_case("SUBSTRING")
                    || w.eq_ignore_ascii_case("SUBSTR")
                    || w.eq_ignore_ascii_case("MID"))
                    && self.at_sym("(")
                {
                    self.advance();
                    let s = self.parse_expr()?;
                    if self.eat_word("FROM") {
                        let start = self.parse_expr()?;
                        let mut args = vec![s, start];
                        if self.eat_word("FOR") {
                            args.push(self.parse_expr()?);
                        }
                        self.expect_sym(")")?;
                        let func = Expr::Func("SUBSTRING".to_string(), args);
                        if self.eat_word("OVER") {
                            return self.parse_window_spec(func);
                        }
                        return Ok(func);
                    }
                    let mut args = vec![s];
                    while self.eat_sym(",") {
                        args.push(self.parse_expr()?);
                    }
                    self.expect_sym(")")?;
                    let func = Expr::Func("SUBSTRING".to_string(), args);
                    if self.eat_word("OVER") {
                        return self.parse_window_spec(func);
                    }
                    return Ok(func);
                }
                // function call first: some function names are also reserved
                // words (LEFT, RIGHT, ...) but `<name>(` is unambiguous
                if self.at_sym("(") {
                    self.advance();
                    let mut args = Vec::new();
                    if !self.at_sym(")") {
                        loop {
                            if self.eat_sym("*") {
                                args.push(Expr::Star);
                            } else if self.eat_word("DISTINCT") {
                                if self.at_sym("*") {
                                    return Err(self.syntax_near("an expression"));
                                }
                                // COUNT(DISTINCT x): keep the marker for the
                                // aggregate evaluator
                                let inner = self.parse_expr()?;
                                args.push(Expr::Func("__DISTINCT".to_string(), vec![inner]));
                            } else {
                                args.push(self.parse_expr()?);
                            }
                            if self.eat_sym(",") {
                                continue;
                            }
                            break;
                        }
                    }
                    self.expect_sym(")")?;
                    let func = Expr::Func(w, args);
                    if self.eat_word("OVER") {
                        return self.parse_window_spec(func);
                    }
                    return Ok(func);
                }
                if is_reserved_word(&w) {
                    return Err(MysqlError::syntax(format!(
                        "You have an error in your SQL syntax near '{}'",
                        w
                    )));
                }
                if self.at_sym(".") {
                    // qualified column reference: keep the qualifier
                    let mut full = w;
                    while self.at_sym(".") {
                        if matches!(self.peek_at(1), Some(Tok::Sym(s)) if s == "*") {
                            break;
                        }
                        self.advance();
                        let part = match self.advance() {
                            Some(Tok::Word(x)) => x,
                            Some(Tok::QuotedIdent(q)) => q,
                            _ => return Err(self.syntax_near("an identifier")),
                        };
                        full.push('.');
                        full.push_str(&part);
                    }
                    return Ok(Expr::Col(full));
                }
                Ok(Expr::Col(w))
            }
            other => Err(MysqlError::syntax(format!(
                "unexpected token in expression: {}",
                other.map(|t| tok_text(&t)).unwrap_or_else(|| "<end>".to_string())
            ))),
        }
    }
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
            if let Some(d) = crate::types::parse_decimal(&Value::Str(n.to_string()), frac as u8) {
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
                if let Some(d) = crate::types::parse_decimal(&Value::Str(n.to_string()), 0) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn p(sql: &str) -> Stmt {
        parse(sql).unwrap_or_else(|e| panic!("parse failed for {:?}: {}", sql, e))
    }

    #[test]
    fn create_table() {
        match p("CREATE TABLE IF NOT EXISTS t (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, name VARCHAR(32) DEFAULT 'x', note TEXT) ENGINE=InnoDB") {
            Stmt::CreateTable { name, if_not_exists, columns, .. } => {
                assert_eq!(name, "t");
                assert!(if_not_exists);
                assert_eq!(columns.len(), 3);
                assert_eq!(columns[0].name.as_ref(), "id");
                assert_eq!(columns[0].ty, DataType::Int);
                assert!(!columns[0].nullable);
                assert!(columns[0].auto_increment);
                assert!(columns[0].primary_key);
                assert_eq!(columns[1].ty, DataType::VarChar(32));
                assert_eq!(columns[1].default, Some(Value::Str("x".into())));
                assert_eq!(columns[2].ty, DataType::Text);
            }
            other => panic!("wrong stmt {:?}", other),
        }
    }

    #[test]
    fn create_with_table_constraints() {
        match p("CREATE TABLE t (a INT, b INT, PRIMARY KEY (a), UNIQUE KEY uk_b (b))") {
            Stmt::CreateTable { columns, indexes, .. } => {
                assert_eq!(columns.len(), 2);
                assert_eq!(indexes.len(), 1);
                assert!(indexes[0].2);
            }
            other => panic!("wrong stmt {:?}", other),
        }
    }

    #[test]
    fn insert_forms() {
        match p("INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')") {
            Stmt::Insert { table, columns, rows } => {
                assert_eq!(table, "t");
                assert_eq!(columns.unwrap(), vec!["a", "b"]);
                assert_eq!(rows.len(), 2);
            }
            other => panic!("wrong stmt {:?}", other),
        }
        match p("INSERT INTO t SET a = 1, b = 'z'") {
            Stmt::Insert { rows, columns, .. } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(columns.unwrap(), vec!["a", "b"]);
            }
            other => panic!("wrong stmt {:?}", other),
        }
        match p("INSERT INTO t VALUES (NULL, -3, 1.5, TRUE)") {
            Stmt::Insert { rows, .. } => assert_eq!(rows[0].len(), 4),
            other => panic!("wrong stmt {:?}", other),
        }
    }

    #[test]
    fn select_shapes() {
        match p("SELECT * FROM t WHERE id >= 1 AND name LIKE 'a%' ORDER BY id DESC LIMIT 2 OFFSET 1") {
            Stmt::Select(s) => {
                assert_eq!(s.items, vec![SelectItem::Star]);
                assert_eq!(s.table.as_deref(), Some("t"));
                assert!(s.filter.is_some());
                assert_eq!(s.order, vec![("id".to_string(), false)]);
                assert_eq!(s.limit, Some(2));
                assert_eq!(s.offset, 1);
            }
            other => panic!("wrong stmt {:?}", other),
        }

        match p("SELECT 1") {
            Stmt::Select(s) => {
                assert!(s.table.is_none());
                assert_eq!(s.items.len(), 1);
            }
            other => panic!("wrong stmt {:?}", other),
        }

        match p("SELECT @@version_comment LIMIT 1") {
            Stmt::Select(s) => match &s.items[0] {
                SelectItem::Expr(Expr::Func(name, _), None) => {
                    assert_eq!(name, "@@version_comment")
                }
                other => panic!("wrong item {:?}", other),
            },
            other => panic!("wrong stmt {:?}", other),
        }

        match p("SELECT id AS i, COUNT(*) FROM t") {
            Stmt::Select(s) => {
                assert_eq!(s.items.len(), 2);
                match &s.items[1] {
                    SelectItem::Expr(Expr::Func(f, args), None) => {
                        assert_eq!(f, "COUNT");
                        assert_eq!(args, &vec![Expr::Star]);
                    }
                    other => panic!("wrong item {:?}", other),
                }
            }
            other => panic!("wrong stmt {:?}", other),
        }

        match parse("SELECT * FROM a JOIN b ON a.id = b.id") {
            Ok(Stmt::Select(sel)) => {
                assert_eq!(sel.joins.len(), 1);
                assert!(sel.joins[0].on.is_some());
            }
            other => panic!("JOIN must parse, got {:?}", other),
        }
        match parse("SELECT * FROM a, b") {
            Ok(Stmt::Select(sel)) => assert_eq!(sel.joins.len(), 1),
            other => panic!("comma join must parse, got {:?}", other),
        }
        // GROUP BY and compound queries parse
        match parse("SELECT a, COUNT(*) FROM t GROUP BY a") {
            Ok(Stmt::Select(sel)) => assert_eq!(sel.group_by.len(), 1),
            other => panic!("GROUP BY must parse, got {:?}", other),
        }
        match parse("SELECT * FROM a UNION SELECT * FROM b") {
            Ok(Stmt::Select(sel)) => {
                assert_eq!(sel.set_ops.len(), 1);
                assert_eq!(sel.set_ops[0].op, SetOpKind::Union);
            }
            other => panic!("UNION must parse, got {:?}", other),
        }
    }

    #[test]
    fn select_expr_precedence() {
        match p("SELECT * FROM t WHERE a = 1 OR b = 2 AND c = 3") {
            Stmt::Select(s) => match s.filter.unwrap() {
                Expr::Bin(_, BinOp::Or, right) => {
                    assert!(matches!(*right, Expr::Bin(_, BinOp::And, _)))
                }
                other => panic!("wrong filter {:?}", other),
            },
            other => panic!("wrong stmt {:?}", other),
        }

        match p("SELECT * FROM t WHERE x BETWEEN 1 AND 5 AND y NOT IN (1, 2)") {
            Stmt::Select(s) => match s.filter.unwrap() {
                Expr::Bin(left, BinOp::And, right) => {
                    assert!(matches!(*left, Expr::Between(_, _, _, false)));
                    assert!(matches!(*right, Expr::In(_, _, true)));
                }
                other => panic!("wrong filter {:?}", other),
            },
            other => panic!("wrong stmt {:?}", other),
        }

        match p("SELECT * FROM t WHERE a IS NOT NULL") {
            Stmt::Select(s) => {
                assert!(matches!(s.filter.unwrap(), Expr::IsNull(_, true)))
            }
            other => panic!("wrong stmt {:?}", other),
        }
    }

    #[test]
    fn dml_statements() {
        match p("UPDATE t SET a = a + 1, b = 'x' WHERE id = 3") {
            Stmt::Update { table, sets, filter } => {
                assert_eq!(table, "t");
                assert_eq!(sets.len(), 2);
                assert!(filter.is_some());
            }
            other => panic!("wrong stmt {:?}", other),
        }
        match p("DELETE FROM t WHERE id < 10") {
            Stmt::Delete { table, filter, .. } => {
                assert_eq!(table, "t");
                assert!(filter.is_some());
            }
            other => panic!("wrong stmt {:?}", other),
        }
        match p("DROP TABLE IF EXISTS `t2`") {
            Stmt::DropTable { names, if_exists } => {
                assert_eq!(names, vec!["t2".to_string()]);
                assert!(if_exists);
            }
            other => panic!("wrong stmt {:?}", other),
        }
        match p("truncate table t") {
            Stmt::Truncate { name } => assert_eq!(name, "t"),
            other => panic!("wrong stmt {:?}", other),
        }
    }

    #[test]
    fn show_and_use() {
        assert!(matches!(p("SHOW TABLES"), Stmt::ShowTables { db: None, like: None, full: false, .. }));
        assert!(matches!(
            p("SHOW FULL TABLES"),
            Stmt::ShowTables { full: true, .. }
        ));
        assert!(matches!(
            p("SHOW TABLES LIKE 'a%'"),
            Stmt::ShowTables { like: Some(_), .. }
        ));
        assert!(matches!(p("SHOW DATABASES"), Stmt::ShowDatabases));
        assert!(matches!(p("SHOW WARNINGS"), Stmt::ShowWarnings));
        assert!(matches!(
            p("SHOW VARIABLES LIKE 'version'"),
            Stmt::ShowVariables { like: Some(_), .. }
        ));
        assert!(matches!(
            p("SHOW CREATE TABLE t"),
            Stmt::ShowCreateTable { .. }
        ));
        assert!(matches!(p("SHOW COLUMNS FROM t"), Stmt::Describe { .. }));
        assert!(matches!(p("DESCRIBE t"), Stmt::Describe { .. }));
        assert!(matches!(p("USE mydb"), Stmt::Use { .. }));
        assert!(matches!(
            p("SET NAMES utf8mb4"),
            Stmt::SetNames { ref charset, .. } if charset == "utf8mb4"
        ));
        assert!(matches!(p("BEGIN"), Stmt::Begin));
        assert!(matches!(p("COMMIT"), Stmt::Commit));
        assert!(matches!(p("ROLLBACK"), Stmt::Rollback));
        assert!(matches!(p("START TRANSACTION"), Stmt::Begin));
        let (stmt, nparams) = parse_with_params("SELECT * FROM t ORDER BY id LIMIT ? OFFSET ?")
            .expect("parse parameterized LIMIT/OFFSET");
        assert_eq!(nparams, 2);
        match stmt {
            Stmt::Select(sel) => {
                assert_eq!(sel.limit_param, Some(0));
                assert_eq!(sel.offset_param, Some(1));
            }
            other => panic!("expected select, got {:?}", other),
        }
    }

    #[test]
    fn syntax_errors_have_code_1064() {
        for bad in ["SELECT FROM", "CREATE TABLE", "INSERT INTO", "UPDATE t", "FOO BAR", "SELECT * FROM"] {
            match parse(bad) {
                Err(e) => assert_eq!(e.code, 1064, "for {:?} got {}", bad, e),
                Ok(other) => panic!("expected error for {:?}, parsed {:?}", bad, other),
            }
        }
    }

    #[test]
    fn trailing_semicolons_ok() {
        assert!(parse("SELECT 1;;;").is_ok());
    }
}
