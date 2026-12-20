use super::*;

impl Parser {
    pub(super) fn parse_select(&mut self) -> SqlResult<SelectStmt> {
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

    pub(super) fn combine_compound(left: SelectStmt, op: SetOpKind, all: bool, right: SelectStmt) -> SelectStmt {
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
                calc_found_rows: false,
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

    pub(super) fn parse_with_clause(&mut self) -> SqlResult<Vec<Cte>> {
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

    pub(super) fn parse_union_except(&mut self) -> SqlResult<SelectStmt> {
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

    pub(super) fn parse_intersect(&mut self) -> SqlResult<SelectStmt> {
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

    pub(super) fn parse_select_primary(&mut self) -> SqlResult<SelectStmt> {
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

    pub(super) fn parse_values_select_core(&mut self) -> SqlResult<SelectStmt> {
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
            calc_found_rows: false,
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

    pub(super) fn parse_select_core(&mut self) -> SqlResult<SelectStmt> {
        self.expect_word("SELECT")?;
        let mut distinct = false;
        let mut calc_found_rows = false;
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
                if self.toks.get(self.pos.saturating_sub(1)).map(|t| match t {
                    Tok::Word(w) => w.eq_ignore_ascii_case("SQL_CALC_FOUND_ROWS"),
                    _ => false,
                }).unwrap_or(false) {
                    calc_found_rows = true;
                }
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
            calc_found_rows,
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
    pub(super) fn parse_joins(&mut self) -> SqlResult<Vec<JoinClause>> {
        let mut joins = Vec::new();
        loop {
            if self.eat_sym(",") {
                let (table, alias, derived) = self.parse_join_target()?;
                joins.push(JoinClause {
                    kind: JoinKind::Inner,
                    natural: false,
                    table,
                    alias,
                    on: None,
                    using: None,
                    derived,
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

            let (table, alias, derived) = self.parse_join_target()?;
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
                derived,
            });
        }
        Ok(joins)
    }

    fn parse_join_target(
        &mut self,
    ) -> SqlResult<(String, Option<String>, Option<Box<SelectStmt>>)> {
        if self.eat_sym("(") {
            if !(self.is_word("SELECT") || self.is_word("WITH")) {
                return Err(self.syntax_near("SELECT"));
            }
            let sub = self.parse_select()?;
            self.expect_sym(")")?;
            let alias = self.parse_alias()?;
            let table = alias.clone().unwrap_or_else(|| "derived".to_string());
            Ok((table, alias, Some(Box::new(sub))))
        } else {
            let table = self.parse_column_name()?;
            let alias = self.parse_alias()?;
            Ok((table, alias, None))
        }
    }

    pub(super) fn parse_select_item(&mut self) -> SqlResult<SelectItem> {
        if self.eat_sym("*") {
            return Ok(SelectItem::Star);
        }
        if let (Some(first), Some(Tok::Sym(dot)), Some(Tok::Sym(star))) =
            (self.peek().cloned(), self.peek_at(1).cloned(), self.peek_at(2).cloned())
        {
            if dot == "." && star == "*" {
                let qualifier = match first {
                    Tok::Word(w) | Tok::QuotedIdent(w) => Some(w),
                    _ => None,
                };
                if let Some(q) = qualifier {
                    self.pos += 3;
                    return Ok(SelectItem::StarOf(q));
                }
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

    pub(super) fn parse_window_spec(&mut self, func: Expr) -> SqlResult<Expr> {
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

    pub(super) fn parse_window_frame(&mut self, units: WindowUnits) -> SqlResult<WindowFrame> {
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

    pub(super) fn parse_frame_bound(&mut self) -> SqlResult<FrameBound> {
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

    pub(super) fn parse_alias(&mut self) -> SqlResult<Option<String>> {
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

    pub(super) fn parse_order_item(&mut self) -> SqlResult<(String, bool)> {
        let start = self.pos;
        let base_params = self.params;
        let e = self.parse_expr()?;
        let name = match &e {
            Expr::Lit(Value::Int(n)) => n.to_string(),
            Expr::Col(s) => s.clone(),
            _ => {
                let rendered = render_tokens(&self.toks[start..self.pos]);
                if self.params != base_params {
                    format!("__expr:@{}:{}", base_params, rendered)
                } else {
                    format!("__expr:{}", rendered)
                }
            }
        };
        let asc = if self.eat_word("ASC") {
            true
        } else {
            !self.eat_word("DESC")
        };
        Ok((name, asc))
    }

    /// Identifier that keeps any `table.` qualifier (for ORDER BY / references).
    pub(super) fn parse_column_name(&mut self) -> SqlResult<String> {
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

    pub(super) fn parse_limit_value(&mut self) -> SqlResult<(Option<u64>, Option<u32>)> {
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

    pub(super) fn parse_limit(&mut self) -> SqlResult<ParsedLimit> {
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
}
