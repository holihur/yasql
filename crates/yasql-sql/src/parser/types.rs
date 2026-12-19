use super::*;

impl Parser {
    pub(super) fn parse_column_def(&mut self) -> SqlResult<(Column, Option<ForeignKey>)> {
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
                let coll = self.option_name()?;
                let info = yasql_core::charset::find_collation(&coll)
                    .ok_or_else(|| MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", coll)))?;
                if !info.supported {
                    return Err(MysqlError::new(1273, "HY000", format!("Unsupported collation: '{}'", coll)));
                }
                if !col.charset.is_empty()
                    && !col.charset.eq_ignore_ascii_case(info.charset)
                {
                    return Err(MysqlError::new(
                        1253,
                        "42000",
                        format!(
                            "COLLATION '{}' is not valid for CHARACTER SET '{}'",
                            info.name, col.charset
                        ),
                    ));
                }
                col.charset = info.charset.into();
                col.collation = info.name.into();
            } else if self.eat_word("CHARACTER") {
                self.expect_word("SET")?;
                let cs = self.option_name()?;
                let info = yasql_core::charset::find_charset(&cs)
                    .filter(|c| c.supported)
                    .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", cs)))?;
                if !col.collation.is_empty() {
                    let current = yasql_core::charset::find_collation(&col.collation);
                    if let Some(ci) = current {
                        if !ci.charset.eq_ignore_ascii_case(info.name) {
                            return Err(MysqlError::new(
                                1253,
                                "42000",
                                format!(
                                    "COLLATION '{}' is not valid for CHARACTER SET '{}'",
                                    ci.name, info.name
                                ),
                            ));
                        }
                    }
                } else {
                    col.collation = info.default_collation.into();
                }
                col.charset = info.name.into();
            } else if self.eat_word("ON") {
                // ON UPDATE CURRENT_TIMESTAMP[(n)]
                self.eat_word("UPDATE");
                let _ = self.advance();
                if self.eat_sym("(") {
                    if !self.at_sym(")") {
                        let _ = self.advance();
                    }
                    let _ = self.expect_sym(")");
                }
            } else if self.eat_word("BINARY") {
                // ignored
            } else if self.eat_word("COLUMN_FORMAT") || self.eat_word("STORAGE") {
                let _ = self.advance();
            } else {
                break;
            }
        }
        Ok((col, inline_fk))
    }

    pub(super) fn parse_default_value(&mut self) -> SqlResult<Option<Value>> {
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
            Some(Tok::Word(w))
                if w.eq_ignore_ascii_case("CURRENT_TIMESTAMP")
                    || w.eq_ignore_ascii_case("LOCALTIME")
                    || w.eq_ignore_ascii_case("LOCALTIMESTAMP")
                    || w.eq_ignore_ascii_case("NOW") =>
            {
                if self.eat_sym("(") {
                    if !self.at_sym(")") {
                        let _ = self.parse_u64()?;
                    }
                    self.expect_sym(")")?;
                }
                Ok(Some(Value::Str("CURRENT_TIMESTAMP".to_string())))
            }
            other => Err(MysqlError::syntax(format!(
                "unsupported DEFAULT value: {:?}",
                other
            ))),
        }
    }

    pub(super) fn parse_cast_type(&mut self) -> SqlResult<DataType> {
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

    pub(super) fn parse_data_type(&mut self) -> SqlResult<DataType> {
        Ok(self.parse_data_type_named()?.0)
    }

    pub(super) fn parse_data_type_named(&mut self) -> SqlResult<(DataType, String)> {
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
            "FLOAT" | "REAL" | "DOUBLE" => {
                if args_str.is_empty() {
                    lower.clone()
                } else {
                    format!("{}({})", lower, argtxt)
                }
            }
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

    pub(super) fn parse_insert(&mut self) -> SqlResult<Stmt> {
        while self.eat_any_word(&["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE"]) {}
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

    pub(super) fn parse_insert_values(&mut self, table: String, columns: Option<Vec<String>>) -> SqlResult<Stmt> {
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

    pub(super) fn parse_value_tuples(&mut self, table: String, columns: Option<Vec<String>>) -> SqlResult<Stmt> {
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

    pub(super) fn parse_ident_list(&mut self) -> SqlResult<Vec<String>> {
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
}
