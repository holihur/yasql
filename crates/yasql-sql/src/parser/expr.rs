use super::*;

impl Parser {
    pub(super) fn parse_expr(&mut self) -> SqlResult<Expr> {
        self.parse_or()
    }

    pub(super) fn parse_or(&mut self) -> SqlResult<Expr> {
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

    pub(super) fn parse_and(&mut self) -> SqlResult<Expr> {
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

    pub(super) fn parse_not(&mut self) -> SqlResult<Expr> {
        if self.eat_word("NOT") {
            let inner = self.parse_not()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_cmp()
    }

    pub(super) fn parse_cmp(&mut self) -> SqlResult<Expr> {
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
                if self.eat_word("NULL") || self.eat_word("UNKNOWN") {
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

    pub(super) fn parse_in_tail(&mut self, left: Expr, negated: bool) -> SqlResult<Expr> {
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

    pub(super) fn parse_between_tail(&mut self, left: Expr, negated: bool) -> SqlResult<Expr> {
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

    pub(super) fn parse_add(&mut self) -> SqlResult<Expr> {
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

    pub(super) fn parse_mul(&mut self) -> SqlResult<Expr> {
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

    pub(super) fn parse_unary(&mut self) -> SqlResult<Expr> {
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
        let mut expr = self.parse_primary()?;
        while self.eat_word("COLLATE") {
            let name = match self.advance() {
                Some(Tok::Word(w)) => w,
                Some(Tok::QuotedIdent(w)) => w,
                _ => return Err(self.syntax_near("a collation name")),
            };
            let coll = yasql_core::charset::find_collation(&name)
                .filter(|c| c.supported)
                .ok_or_else(|| {
                    MysqlError::new(1273, "HY000", format!("Unknown collation: '{}'", name))
                })?;
            expr = Expr::Func(
                "__COLLATE".to_string(),
                vec![expr, Expr::Lit(Value::Str(coll.name.to_string()))],
            );
        }
        Ok(expr)
    }

    pub(super) fn parse_primary(&mut self) -> SqlResult<Expr> {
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
                                yasql_core::types::encode_blob_string(&s),
                            )));
                        }
                        let cs = &w[1..];
                        let info = yasql_core::charset::find_charset(cs)
                            .filter(|c| c.supported)
                            .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", cs)))?;
                        return Ok(Expr::Func(
                            "__CONVERT_CHARSET".to_string(),
                            vec![Expr::Lit(Value::Str(s)), Expr::Lit(Value::Str(info.name.to_string()))],
                        ));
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
                        vec![amount, Expr::Lit(yasql_core::types::Value::Str(unit))],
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
                    if self.is_word("DATETIME") || self.is_word("TIMESTAMP") {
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
                            "__CAST_DATETIME_FSP".to_string(),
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
                    if self.eat_word("CHARACTER") {
                        self.expect_word("SET")?;
                        let cs = self.ident()?;
                        let info = yasql_core::charset::find_charset(&cs)
                            .filter(|c| c.supported)
                            .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", cs)))?;
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CONVERT_CHARSET".to_string(),
                            vec![inner, Expr::Lit(Value::Str(info.name.to_string()))],
                        ));
                    }
                    self.expect_sym(")")?;
                    return Ok(Expr::Cast(Box::new(inner), ty));
                }
                if w.eq_ignore_ascii_case("CONVERT") && self.at_sym("(") {
                    self.advance();
                    let inner = self.parse_expr()?;
                    if self.eat_word("USING") {
                        let cs = self.ident()?;
                        let info = yasql_core::charset::find_charset(&cs)
                            .filter(|c| c.supported)
                            .ok_or_else(|| MysqlError::new(1115, "42000", format!("Unknown character set: '{}'", cs)))?;
                        self.expect_sym(")")?;
                        return Ok(Expr::Func(
                            "__CONVERT_CHARSET".to_string(),
                            vec![inner, Expr::Lit(Value::Str(info.name.to_string()))],
                        ));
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
                    if self.is_word("DATETIME") || self.is_word("TIMESTAMP") {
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
                            "__CAST_DATETIME_FSP".to_string(),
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
                if w.eq_ignore_ascii_case("DEFAULT") {
                    return Ok(Expr::Default);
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
