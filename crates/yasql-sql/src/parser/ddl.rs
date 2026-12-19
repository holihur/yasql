use super::*;

impl Parser {
    pub(super) fn parse_create(&mut self) -> SqlResult<Stmt> {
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
            // table options (ENGINE=..., DEFAULT CHARSET=..., COLLATE=..., COMMENT=...)
            let mut comment = String::new();
            let mut charset_opt: Option<String> = None;
            let mut collation_opt: Option<String> = None;
            while !self.at_end() && !self.at_sym(";") {
                if self.eat_word("COMMENT") {
                    let _ = self.eat_sym("=");
                    if let Some(Tok::Str(c)) = self.peek().cloned() {
                        self.advance();
                        comment = c;
                        continue;
                    }
                    comment = self.parse_string_literal()?;
                } else if self.eat_word("DEFAULT") || self.is_word("CHARSET") || self.is_word("CHARACTER") || self.is_word("COLLATE") {
                    if self.eat_word("CHARSET") || (self.eat_word("CHARACTER") && { self.expect_word("SET")?; true }) {
                        let _ = self.eat_sym("=");
                        let v = self.option_name()?;
                        let info = yasql_core::charset::find_charset(&v)
                            .filter(|c| c.supported)
                            .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", v)))?;
                        charset_opt = Some(info.name.to_string());
                    } else if self.eat_word("COLLATE") {
                        let _ = self.eat_sym("=");
                        let v = self.option_name()?;
                        let info = yasql_core::charset::find_collation(&v)
                            .filter(|c| c.supported)
                            .ok_or_else(|| MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", v)))?;
                        collation_opt = Some(info.name.to_string());
                        if charset_opt.is_none() { charset_opt = Some(info.charset.to_string()); }
                    } else {
                        break;
                    }
                } else {
                    self.advance();
                }
            }
            if let (Some(cs), Some(coll)) = (&charset_opt, &collation_opt) {
                let ci = yasql_core::charset::find_collation(coll).unwrap();
                if !ci.charset.eq_ignore_ascii_case(cs) {
                    return Err(MysqlError::new(1253, "42000", format!("COLLATION '{}' is not valid for CHARACTER SET '{}'", coll, cs)));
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
                charset: charset_opt,
                collation: collation_opt,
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
            let mut charset: Option<String> = None;
            let mut collation: Option<String> = None;
            while !self.at_end() && !self.at_sym(";") {
                if self.eat_word("DEFAULT") || self.is_word("CHARSET") || self.is_word("CHARACTER") || self.is_word("COLLATE") {
                    if self.eat_word("CHARSET")
                        || (self.eat_word("CHARACTER") && {
                            self.expect_word("SET")?;
                            true
                        })
                    {
                        let _ = self.eat_sym("=");
                        let v = self.option_name()?;
                        let info = yasql_core::charset::find_charset(&v)
                            .filter(|c| c.supported)
                            .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", v)))?;
                        charset = Some(info.name.to_string());
                    } else if self.eat_word("COLLATE") {
                        let _ = self.eat_sym("=");
                        let v = self.option_name()?;
                        let info = yasql_core::charset::find_collation(&v)
                            .filter(|c| c.supported)
                            .ok_or_else(|| MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", v)))?;
                        collation = Some(info.name.to_string());
                        if charset.is_none() {
                            charset = Some(info.charset.to_string());
                        }
                    } else {
                        self.advance();
                    }
                } else {
                    self.advance();
                }
            }
            let mut final_coll = collation;
            if let Some(cs) = &charset {
                let info = yasql_core::charset::find_charset(cs).unwrap();
                if let Some(c) = &final_coll {
                    let ci = yasql_core::charset::require_supported_collation(c)
                        .map_err(|_| MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", c)))?;
                    if !ci.charset.eq_ignore_ascii_case(cs) {
                        return Err(MysqlError::new(1253, "42000", format!("COLLATION '{}' is not valid for CHARACTER SET '{}'", c, cs)));
                    }
                } else {
                    final_coll = Some(info.default_collation.to_string());
                }
            }
            Ok(Stmt::CreateDatabase {
                name: db,
                if_not_exists,
                charset,
                collation: final_coll,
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
            let mut prefixes = Vec::new();
            loop {
                if self.at_sym("(") {
                    self.skip_functional_index_expr()?;
                    columns.push(FUNCTIONAL_INDEX_MARKER.to_string());
                } else {
                    columns.push(self.parse_column_name()?);
                }
                let prefix = if self.eat_sym("(") {
                    let p = self.parse_u64()? as u32;
                    self.expect_sym(")")?;
                    if p == 0 {
                        return Err(MysqlError::new(1071, "42000", "Specified key was too long; max key length is 0 bytes"));
                    }
                    Some(p)
                } else {
                    None
                };
                prefixes.push(prefix);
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
                prefixes,
                unique,
            })
        } else {
            Err(self.syntax_near("TABLE"))
        }
    }

    fn skip_functional_index_expr(&mut self) -> SqlResult<()> {
        self.expect_sym("(")?;
        let mut depth = 1usize;
        while depth > 0 {
            match self.advance() {
                Some(Tok::Sym(s)) if s == "(" => depth += 1,
                Some(Tok::Sym(s)) if s == ")" => depth -= 1,
                Some(_) => {}
                None => return Err(self.syntax_near(")")),
            }
        }
        Ok(())
    }

    pub(super) fn parse_create_view(&mut self, or_replace: bool) -> SqlResult<Stmt> {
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

    pub(super) fn parse_create_trigger(&mut self) -> SqlResult<Stmt> {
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

    pub(super) fn parse_create_routine(&mut self, kind: &str) -> SqlResult<Stmt> {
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

    pub(super) fn parse_drop(&mut self) -> SqlResult<Stmt> {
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
            self.eat_any_word(&["RESTRICT", "CASCADE"]);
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
    pub(super) fn parse_fk_action(&mut self) -> SqlResult<FkAction> {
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

    pub(super) fn parse_fk_actions(&mut self) -> SqlResult<(FkAction, FkAction)> {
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
    pub(super) fn parse_references_tail(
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
    pub(super) fn parse_fk_constraint_tail(&mut self, name: Option<String>) -> SqlResult<ForeignKey> {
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

    pub(super) fn parse_index_specs(&mut self) -> SqlResult<Vec<(String, Option<u32>)>> {
        self.expect_sym("(")?;
        let mut cols = Vec::new();
        loop {
            let name = if self.at_sym("(") {
                self.skip_functional_index_expr()?;
                FUNCTIONAL_INDEX_MARKER.to_string()
            } else {
                self.parse_column_name()?
            };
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

    pub(super) fn parse_table_constraint(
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
            self.skip_index_options()?;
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
            self.skip_index_options()?;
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
                self.skip_index_options()?;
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
            self.skip_index_options()?;
            let name = idx_name.unwrap_or_else(|| cols.first().map(|c| c.0.clone()).unwrap_or_default());
            indexes.push((name, cols, false));
            return Ok(None);
        }

        // CHECK / FULLTEXT / SPATIAL: accepted and ignored
        self.skip_until_top_level(&[","])?;
        Ok(None)
    }

    fn skip_index_options(&mut self) -> SqlResult<()> {
        loop {
            if self.eat_word("USING") {
                let _ = self.ident();
            } else if self.eat_word("COMMENT") {
                let _ = self.parse_string_literal()?;
            } else if self.eat_word("KEY_BLOCK_SIZE") {
                let _ = self.eat_sym("=");
                let _ = self.advance();
            } else if self.eat_word("WITH") {
                let _ = self.eat_word("PARSER");
                let _ = self.ident();
            } else if self.eat_word("VISIBLE") || self.eat_word("INVISIBLE") {
            } else {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn parse_alter(&mut self) -> SqlResult<Stmt> {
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
                    let idx_name = cname
                        .clone()
                        .or(name)
                        .unwrap_or_else(|| cols.first().map(|c| c.0.clone()).unwrap_or_default());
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
            } else if self.eat_word("RENAME") {
                if self.eat_word("COLUMN") {
                    let old = self.ident()?;
                    self.expect_word("TO")?;
                    let new = self.ident()?;
                    column_ops.push(AlterColumnOp::RenameColumn { old, new });
                } else if self.eat_word("INDEX") || self.eat_word("KEY") {
                    let old = self.ident()?;
                    self.expect_word("TO")?;
                    let new = self.ident()?;
                    column_ops.push(AlterColumnOp::RenameIndex { old, new });
                } else {
                    self.eat_word("TO").then_some(()).or_else(|| self.eat_word("AS").then_some(()));
                    let new = self.parse_column_name()?;
                    column_ops.push(AlterColumnOp::RenameTable(new));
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
                    column_ops.push(AlterColumnOp::DropConstraint(self.ident()?));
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

    pub(super) fn parse_if_not_exists(&mut self) -> SqlResult<bool> {
        if self.eat_word("IF") {
            self.expect_word("NOT")?;
            self.expect_word("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Consume tokens until one of `stops` is seen at nesting depth 0.
    pub(super) fn skip_until_top_level(&mut self, stops: &[&str]) -> SqlResult<()> {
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
}
