use super::*;

impl Parser {
    pub(super) fn parse_update(&mut self) -> SqlResult<Stmt> {
        while self.eat_any_word(&["LOW_PRIORITY", "IGNORE"]) {}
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
                "parameter placeholders are not supported in UPDATE LIMIT",
            ));
        }
        Ok(Stmt::Update {
            table,
            sets,
            filter,
            order_by,
            limit: lim.limit,
        })
    }

    pub(super) fn parse_delete(&mut self) -> SqlResult<Stmt> {
        while self.eat_any_word(&["LOW_PRIORITY", "QUICK", "IGNORE"]) {}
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

    pub(super) fn parse_isolation_phrase(&mut self) -> SqlResult<String> {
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
    pub(super) fn parse_set(&mut self) -> SqlResult<Stmt> {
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
            let session_scope = self.is_word("SESSION");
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
                        session: session_scope,
                        level: Some(level),
                        read_only,
                    });
                }
                return Ok(Stmt::SetIsolation { global, level });
            }
            if read_only.is_some() {
                return Ok(Stmt::SetTransaction {
                    global,
                    session: session_scope,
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
                return Ok(Stmt::SetTransaction { global: false, session: false, level, read_only });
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

    pub(super) fn parse_set_value(&mut self) -> SqlResult<Expr> {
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

    pub(super) fn parse_set_system_rest(&mut self, first_name: String, first_value: Expr) -> SqlResult<Stmt> {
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

    pub(super) fn parse_show(&mut self) -> SqlResult<Stmt> {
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
        } else if self.is_word("CHARACTER") && matches!(self.peek_at(1), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("SET"))
            || self.eat_word("CHARSET")
        {
            if self.is_word("CHARACTER") { self.advance(); self.advance(); }
            let like = if self.eat_word("LIKE") { Some(self.parse_string_literal()?) } else { None };
            let filter = if self.eat_word("WHERE") { Some(self.parse_expr()?) } else { None };
            Ok(Stmt::ShowCharacterSet { like, filter })
        } else if self.eat_word("COLLATION") {
            let like = if self.eat_word("LIKE") { Some(self.parse_string_literal()?) } else { None };
            let filter = if self.eat_word("WHERE") { Some(self.parse_expr()?) } else { None };
            Ok(Stmt::ShowCollation { like, filter })
        } else if self.eat_word("ENGINES") {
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
}
