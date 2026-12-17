//! Hand-written SQL tokenizer. Keeps string values and identifier text intact,
//! records `?` placeholders and skips comments.

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    /// Bare identifier or keyword (original case preserved).
    Word(String),
    /// Backtick-quoted identifier.
    QuotedIdent(String),
    /// String literal contents (escapes already resolved).
    Str(String),
    /// Numeric literal as written.
    Num(String),
    /// Operator or punctuation: `( ) , ; . = <> < <= > >= + - * / % ! && ||`
    Sym(String),
    /// UTF-8 BOM-free `?` placeholder.
    Placeholder,
}

pub fn tokenize(sql: &str) -> Vec<Tok> {
    let bytes: Vec<char> = sql.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let c = bytes[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '#' => {
                while i < bytes.len() && bytes[i] != '\n' {
                    i += 1;
                }
            }
            '-' if i + 1 < bytes.len() && bytes[i + 1] == '-' => {
                while i < bytes.len() && bytes[i] != '\n' {
                    i += 1;
                }
            }
            '/' if i + 1 < bytes.len() && bytes[i + 1] == '*' => {
                // Executable comments:
                //   `/*!##### ... */`   MySQL / MariaDB: run contents when
                //                       ##### <= server version (80000).
                //   `/*M!##### ... */`  MariaDB-only: skip on this MySQL-
                //                       compatible server (mysqldump emits
                //                       sandbox/version guards this way).
                let maria_ver = i + 3 < bytes.len()
                    && bytes[i + 2] == 'M'
                    && bytes[i + 3] == '!';
                let mysql_ver = i + 2 < bytes.len() && bytes[i + 2] == '!';
                if mysql_ver && !maria_ver {
                    i += 3;
                    let ver_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let ver: u32 = bytes[ver_start..i]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .unwrap_or(0);
                    let start = i;
                    let mut j = i;
                    while j + 1 < bytes.len() && !(bytes[j] == '*' && bytes[j + 1] == '/') {
                        j += 1;
                    }
                    if ver == 0 || ver <= 80000 {
                        let inner: String = bytes[start..j].iter().collect();
                        toks.extend(tokenize(&inner));
                    }
                    i = (j + 2).min(bytes.len());
                } else {
                    i += 2;
                    while i + 1 < bytes.len() && !(bytes[i] == '*' && bytes[i + 1] == '/') {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                }
            }
            '\'' | '"' => {
                let quote = c;
                i += 1;
                let mut s = String::new();
                while i < bytes.len() {
                    let ch = bytes[i];
                    if ch == '\\' && i + 1 < bytes.len() {
                        let esc = bytes[i + 1];
                        if esc == '%' || esc == '_' {
                            s.push('\\');
                            s.push(esc);
                        } else {
                            s.push(match esc {
                                'n' => '\n',
                                't' => '\t',
                                'r' => '\r',
                                '0' => '\0',
                                'b' => '\u{8}',
                                'Z' => '\u{1a}',
                                other => other,
                            });
                        }
                        i += 2;
                        continue;
                    }
                    if ch == quote {
                        // doubled quote is an escaped quote
                        if i + 1 < bytes.len() && bytes[i + 1] == quote {
                            s.push(quote);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    s.push(ch);
                    i += 1;
                }
                toks.push(Tok::Str(s));
            }
            '`' => {
                i += 1;
                let mut s = String::new();
                while i < bytes.len() {
                    if bytes[i] == '`' {
                        if i + 1 < bytes.len() && bytes[i + 1] == '`' {
                            s.push('`');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    s.push(bytes[i]);
                    i += 1;
                }
                toks.push(Tok::QuotedIdent(s));
            }
            '?' => {
                toks.push(Tok::Placeholder);
                i += 1;
            }
            '0' if i + 2 < bytes.len()
                && (bytes[i + 1] == 'x' || bytes[i + 1] == 'X')
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let start = i;
                i += 2;
                while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let text: String = bytes[start..i].iter().collect();
                toks.push(Tok::Word(text));
            }
            c if c.is_ascii_digit() || (c == '.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()) => {
                let start = i;
                let mut seen_dot = false;
                let mut seen_exp = false;
                while i < bytes.len() {
                    let ch = bytes[i];
                    if ch.is_ascii_digit() {
                        i += 1;
                    } else if ch == '.' && !seen_dot && !seen_exp {
                        seen_dot = true;
                        i += 1;
                    } else if (ch == 'e' || ch == 'E') && !seen_exp && i + 1 < bytes.len() {
                        let nxt = bytes[i + 1];
                        if nxt.is_ascii_digit() || ((nxt == '+' || nxt == '-')
                            && i + 2 < bytes.len()
                            && bytes[i + 2].is_ascii_digit())
                        {
                            seen_exp = true;
                            i += 2;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                let text: String = bytes[start..i].iter().collect();
                toks.push(Tok::Num(text));
            }
            c if c.is_alphabetic() || c == '_' || c == '$' || c == '@' => {
                let start = i;
                while i < bytes.len() {
                    let ch = bytes[i];
                    if ch.is_alphanumeric() || ch == '_' || ch == '$' || ch == '@' {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let text: String = bytes[start..i].iter().collect();
                toks.push(Tok::Word(text));
            }
            _ => {
                // multi-character operators first
                let three: String = bytes[i..(i + 3).min(bytes.len())].iter().collect();
                if three == "<=>" {
                    toks.push(Tok::Sym(three));
                    i += 3;
                    continue;
                }
                let two: String = bytes[i..(i + 2).min(bytes.len())].iter().collect();
                if ["<=", ">=", "<>", "!=", "&&", "||", ":=", "<<", ">>"].contains(&two.as_str()) {
                    toks.push(Tok::Sym(two));
                    i += 2;
                } else {
                    toks.push(Tok::Sym(c.to_string()));
                    i += 1;
                }
            }
        }
    }

    toks
}

/// Number of `?` placeholders outside strings/comments.
pub fn count_placeholders(sql: &str) -> usize {
    tokenize(sql)
        .iter()
        .filter(|t| matches!(t, Tok::Placeholder))
        .count()
}


/// True when `sql` is a CREATE PROCEDURE/FUNCTION/TRIGGER statement whose
/// BEGIN..END compound body is still open (so semicolons inside the body must
/// not split the statement).
fn routine_statement_open(sql: &str) -> bool {
    let chars: Vec<char> = sql.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' | '`' => {
                let quote = c;
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && quote != '`' && i + 1 < chars.len() {
                        i += 2;
                        continue;
                    }
                    if chars[i] == quote {
                        if i + 1 < chars.len() && chars[i + 1] == quote {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '-' if i + 1 < chars.len() && chars[i + 1] == '-' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if i + 1 < chars.len() && chars[i + 1] == '*' => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
            }
            c if c.is_alphabetic() || c == '_' || c == '$' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                    i += 1;
                }
                let w: String = chars[start..i].iter().collect();
                words.push(w.to_ascii_uppercase());
            }
            _ => i += 1,
        }
    }
    let is_ddl = words.first().map(|s| s.as_str()) == Some("CREATE")
        && words.iter().take(6).any(|w| {
            matches!(w.as_str(), "TRIGGER" | "PROCEDURE" | "FUNCTION")
        })
        && !words.iter().take(4).any(|w| {
            matches!(w.as_str(), "TABLE" | "VIEW" | "DATABASE" | "SCHEMA" | "INDEX")
        });
    if !is_ddl {
        return false;
    }
    let mut begin_depth = 0i32;
    let mut case_depth = 0i32;
    let mut saw_begin = false;
    for idx in 0..words.len() {
        match words[idx].as_str() {
            "BEGIN" => {
                begin_depth += 1;
                saw_begin = true;
            }
            "CASE" => case_depth += 1,
            "END" => {
                let next = words.get(idx + 1).map(|s| s.as_str()).unwrap_or("");
                if matches!(next, "IF" | "WHILE" | "LOOP" | "REPEAT") {
                    // closes IF/WHILE/LOOP, not a BEGIN block
                } else if case_depth > 0 {
                    case_depth -= 1;
                } else if begin_depth > 0 {
                    begin_depth -= 1;
                }
            }
            _ => {}
        }
    }
    saw_begin && begin_depth > 0
}

/// Split a multi-statement string on top-level semicolons.
pub fn split_statements(sql: &str) -> Vec<String> {
    // Fast path: no semicolon at all means a single statement (also avoids
    // the char-vector copy for the common single-query case).
    if !sql.as_bytes().contains(&b';') {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        return vec![trimmed.to_string()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' | '`' => {
                let quote = c;
                current.push(c);
                i += 1;
                while i < chars.len() {
                    let ch = chars[i];
                    current.push(ch);
                    if ch == '\\' && quote != '`' && i + 1 < chars.len() {
                        current.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if ch == quote {
                        if i + 1 < chars.len() && chars[i + 1] == quote {
                            current.push(quote);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    current.push(chars[i]);
                    i += 1;
                }
            }
            '-' if i + 1 < chars.len() && chars[i + 1] == '-' => {
                while i < chars.len() && chars[i] != '\n' {
                    current.push(chars[i]);
                    i += 1;
                }
            }
            '/' if i + 1 < chars.len() && chars[i + 1] == '*' => {
                current.push(c);
                current.push(chars[i + 1]);
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    current.push(chars[i]);
                    i += 1;
                }
                if i + 1 < chars.len() {
                    current.push(chars[i]);
                    current.push(chars[i + 1]);
                    i += 2;
                } else {
                    i = chars.len();
                }
            }
            ';' => {
                if routine_statement_open(&current) {
                    current.push(';');
                    i += 1;
                } else {
                    let trimmed = current.trim().to_string();
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                    }
                    current.clear();
                    i += 1;
                }
            }
            _ => {
                current.push(c);
                i += 1;
            }
        }
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        out.push(trimmed);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(sql: &str) -> Vec<String> {
        tokenize(sql)
            .into_iter()
            .map(|t| match t {
                Tok::Word(w) => w,
                Tok::Num(n) => format!("#{}", n),
                Tok::Str(s) => format!("'{}'", s),
                Tok::Sym(s) => s,
                Tok::QuotedIdent(s) => format!("`{}`", s),
                Tok::Placeholder => "?".to_string(),
            })
            .collect()
    }

    #[test]
    fn basic_select() {
        assert_eq!(
            words("SELECT id, name FROM t WHERE id >= 10;"),
            vec!["SELECT", "id", ",", "name", "FROM", "t", "WHERE", "id", ">=", "#10", ";"]
        );
    }

    #[test]
    fn strings_and_escapes() {
        assert_eq!(words(r"'a''b'"), vec!["'a'b'"]);
        assert_eq!(words(r"'a\'b'"), vec!["'a'b'"]);
        assert_eq!(words(r"'x\ny'"), vec!["'x\ny'"]);
        assert_eq!(words(r#""dq""#), vec!["'dq'"]);
        assert_eq!(words("`sel ect`"), vec!["`sel ect`"]);
    }

    #[test]
    fn comments_skipped() {
        assert_eq!(words("SELECT 1 -- trailing\n-- whole line\n# hash\n/* block */"), vec!["SELECT", "#1"]);
        assert_eq!(words("SELECT /* inline */ 2"), vec!["SELECT", "#2"]);
    }

    #[test]
    fn placeholders_counted_outside_strings() {
        assert_eq!(count_placeholders("SELECT * FROM t WHERE id = ?"), 1);
        assert_eq!(count_placeholders("INSERT INTO t VALUES (?, ?)"), 2);
        assert_eq!(count_placeholders("SELECT '?' , ?"), 1);
        assert_eq!(count_placeholders("SELECT `?`, ?"), 1);
        assert_eq!(count_placeholders("SELECT 1"), 0);
    }

    #[test]
    fn statement_splitting() {
        assert_eq!(
            split_statements("CREATE TABLE t(a int); INSERT INTO t VALUES ('a;b'); SELECT 1;"),
            vec![
                "CREATE TABLE t(a int)".to_string(),
                "INSERT INTO t VALUES ('a;b')".to_string(),
                "SELECT 1".to_string()
            ]
        );
        assert_eq!(split_statements("SELECT 1"), vec!["SELECT 1".to_string()]);
        assert!(split_statements(" ; ; ").is_empty());
    }

    #[test]
    fn numbers() {
        assert_eq!(words("1 2.5 .5 3e4 -7"), vec!["#1", "#2.5", "#.5", "#3e4", "-", "#7"]);
    }
}
