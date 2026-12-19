use super::*;

impl Parser {
    pub(super) fn parse_stmt(&mut self) -> SqlResult<Stmt> {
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
            "COMMIT" => {
                self.drain();
                Ok(Stmt::Commit)
            }
            "ROLLBACK" => {
                self.advance();
                if self.eat_word("TO") {
                    self.eat_word("SAVEPOINT");
                    let name = self.ident()?.to_ascii_lowercase();
                    self.drain();
                    Ok(Stmt::RollbackToSavePoint(name))
                } else {
                    self.drain();
                    Ok(Stmt::Rollback)
                }
            }
            "SAVEPOINT" => {
                self.advance();
                let name = self.ident()?.to_ascii_lowercase();
                self.drain();
                Ok(Stmt::SavePoint(name))
            }
            "RELEASE" => {
                self.advance();
                self.eat_word("SAVEPOINT");
                let name = self.ident()?.to_ascii_lowercase();
                self.drain();
                Ok(Stmt::ReleaseSavePoint(name))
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
            "FLUSH" | "LOCK" | "UNLOCK" | "DO"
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

    pub(super) fn parse_stmt_list_until(&mut self, stops: &[&str]) -> SqlResult<Vec<Stmt>> {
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

    pub(super) fn parse_account_name(&mut self) -> SqlResult<(String, String)> {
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

    pub(super) fn parse_create_user(&mut self) -> SqlResult<Stmt> {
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

    pub(super) fn parse_grant(&mut self, is_grant: bool) -> SqlResult<Stmt> {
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
}
