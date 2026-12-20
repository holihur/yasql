use super::*;

thread_local! {
    static DERIVED_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn in_derived() -> bool {
    DERIVED_DEPTH.with(|d| d.get() > 0)
}

pub(crate) struct DerivedGuard;
impl DerivedGuard {
    pub(crate) fn enter() -> DerivedGuard {
        DERIVED_DEPTH.with(|d| d.set(d.get() + 1));
        DerivedGuard
    }
}
impl Drop for DerivedGuard {
    fn drop(&mut self) {
        DERIVED_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

pub(crate) fn only_full_group_mode(session: &Session) -> bool {
    session
        .sql_mode
        .split(',')
        .any(|m| m.trim().eq_ignore_ascii_case("ONLY_FULL_GROUP_BY"))
}

pub(crate) fn expr_text_norm(e: &Expr) -> String {
    expr_text(e)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
}

pub(crate) fn group_by_error(col: &str) -> MysqlError {
    MysqlError::new(
        1055,
        "42000",
        format!(
            "Expression is not in GROUP BY clause and contains nonaggregated column '{}' which is not functionally dependent on columns in GROUP BY clause; this is incompatible with sql_mode=only_full_group_by",
            col
        ),
    )
}

pub(crate) struct GroupCheck<'a> {
    pub(crate) src_cols: &'a [Column],
    pub(crate) group_cols: HashSet<usize>,
    pub(crate) group_texts: HashSet<String>,
    pub(crate) pk_dependent: bool,
}

impl GroupCheck<'_> {
    pub(crate) fn check(&self, e: &Expr) -> SqlResult<()> {
        if self.group_texts.contains(&expr_text_norm(e)) {
            return Ok(());
        }
        match e {
            Expr::Lit(_) | Expr::Star | Expr::Param(_) | Expr::UserVar(_) | Expr::Default => Ok(()),
            Expr::Col(name) => {
                if self.pk_dependent {
                    return Ok(());
                }
                match resolve_column(self.src_cols, name) {
                    Ok(idx) => {
                        if self.group_cols.contains(&idx)
                            || self
                                .group_texts
                                .contains(&name.to_ascii_lowercase())
                        {
                            Ok(())
                        } else {
                            Err(group_by_error(name))
                        }
                    }
                    // Outer/correlated/alias reference: let evaluation handle it.
                    Err(err) if err.code == 1054 => Ok(()),
                    Err(err) => Err(err),
                }
            }
            Expr::Func(name, _) if is_aggregate_name(name) => Ok(()),
            Expr::Func(name, _) if name.eq_ignore_ascii_case("ANY_VALUE") => Ok(()),
            Expr::Window { .. } | Expr::Subquery(_) => Ok(()),
            Expr::Func(_, args) => {
                for a in args {
                    self.check(a)?;
                }
                Ok(())
            }
            Expr::Bin(l, _, r) => {
                self.check(l)?;
                self.check(r)
            }
            Expr::Not(x) | Expr::Neg(x) | Expr::IsNull(x, _) | Expr::Cast(x, _) => self.check(x),
            Expr::Like(a, b, _) => {
                self.check(a)?;
                self.check(b)
            }
            Expr::In(a, list, _) => {
                self.check(a)?;
                for x in list {
                    self.check(x)?;
                }
                Ok(())
            }
            Expr::Between(a, b, c, _) => {
                self.check(a)?;
                self.check(b)?;
                self.check(c)
            }
            Expr::Case {
                operand,
                whens,
                default,
            } => {
                if let Some(o) = operand {
                    self.check(o)?;
                }
                for (c, v) in whens {
                    self.check(c)?;
                    self.check(v)?;
                }
                if let Some(d) = default {
                    self.check(d)?;
                }
                Ok(())
            }
            Expr::InSubquery { lhs, .. } => self.check(lhs),
            Expr::Row(items) => {
                for it in items {
                    self.check(it)?;
                }
                Ok(())
            }
        }
    }
}

fn filter_eq_col_lit(e: &Expr, name: &str) -> bool {
    match e {
        Expr::Bin(l, BinOp::Eq, r) => {
            (matches!(&**l, Expr::Col(c) if c.eq_ignore_ascii_case(name)) && matches!(&**r, Expr::Lit(_)))
                || (matches!(&**r, Expr::Col(c) if c.eq_ignore_ascii_case(name)) && matches!(&**l, Expr::Lit(_)))
                || filter_eq_col_lit(l, name)
                || filter_eq_col_lit(r, name)
        }
        Expr::Bin(l, BinOp::And, r) | Expr::Bin(l, BinOp::Or, r) => {
            filter_eq_col_lit(l, name) || filter_eq_col_lit(r, name)
        }
        Expr::Not(x) => filter_eq_col_lit(x, name),
        _ => false,
    }
}

pub(crate) fn validate_only_full_group_by(
    session: &Session,
    sel: &SelectStmt,
    src_cols: &[Column],
    source_schema: Option<&TableSchema>,
    out_cols: &[Column],
    grouped: bool,
) -> SqlResult<()> {
    if !grouped || !only_full_group_mode(session) {
        return Ok(());
    }
    let group_exprs = resolve_group_by(&sel.group_by, &sel.items)?;
    let mut group_cols: HashSet<usize> = HashSet::new();
    for g in &group_exprs {
        if let Expr::Col(name) = g {
            if let Ok(idx) = resolve_column(src_cols, name) {
                group_cols.insert(idx);
            }
        }
    }
    let pk_dependent = source_schema
        .map(|sc| {
            let pks: Vec<usize> = sc
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.primary_key)
                .map(|(i, _)| i)
                .collect();
            !pks.is_empty() && pks.iter().all(|pi| group_cols.contains(pi))
        })
        .unwrap_or(false);
    let mut group_texts: HashSet<String> = group_exprs.iter().map(expr_text_norm).collect();
    for item in &sel.items {
        if let SelectItem::Expr(e, Some(alias)) = item {
            if group_texts.contains(&expr_text_norm(e)) {
                group_texts.insert(alias.to_ascii_lowercase());
            }
        }
    }
    let check = GroupCheck {
        src_cols,
        group_cols,
        group_texts,
        pk_dependent,
    };
    for item in &sel.items {
        match item {
            SelectItem::Star | SelectItem::StarOf(_) => {
                if !pk_dependent {
                    return Err(group_by_error("*"));
                }
            }
            SelectItem::Col(name) => check.check(&Expr::Col(name.clone()))?,
            SelectItem::Expr(e, _) => check.check(e)?,
        }
    }
    if let Some(h) = &sel.having {
        check.check(h)?;
    }
    for (name, _) in &sel.order {
        if name.starts_with("__expr:") || name.parse::<usize>().is_ok() {
            continue;
        }
        // Output aliases are allowed in ORDER BY.
        if find_column(out_cols, name).is_some() && find_column(src_cols, name).is_none() {
            continue;
        }
        if let Ok(idx) = resolve_column(src_cols, name) {
            if !pk_dependent
                && !check.group_cols.contains(&idx)
                && !filter_eq_col_lit(sel.filter.as_ref().unwrap_or(&Expr::Lit(Value::Null)), name)
            {
                return Err(group_by_error(name));
            }
        }
    }
    Ok(())
}

fn column_sort_collation(cols: &[Column], idx: usize) -> Option<String> {
    cols.get(idx).and_then(|c| {
        if matches!(c.ty, DataType::VarChar(_) | DataType::Text) {
            let coll = crate::engine::expr::effective_column_collation(c);
            if coll.is_empty() { None } else { Some(coll) }
        } else {
            None
        }
    })
}

fn proj_sort_collation(
    proj: &Proj,
    src_cols: &[Column],
    out_cols: &[Column],
    conn_coll: &str,
) -> SqlResult<Option<String>> {
    match proj {
        Proj::Source(si) => Ok(column_sort_collation(src_cols, *si)),
        Proj::Value(e) => Ok(crate::engine::expr::collation_for_expr(e, src_cols, conn_coll)?
            .or(crate::engine::expr::collation_for_expr(e, out_cols, conn_coll)?)),
    }
}

fn order_name_collation(
    name: &str,
    proj: &[Proj],
    out_cols: &[Column],
    src_cols: &[Column],
    conn_coll: &str,
) -> SqlResult<Option<String>> {
    if name.starts_with("__expr:") {
        let e = yasql_sql::parser::parse_order_expr_sql(name)?;
        return Ok(crate::engine::expr::collation_for_expr(&e, src_cols, conn_coll)?
            .or(crate::engine::expr::collation_for_expr(&e, out_cols, conn_coll)?));
    }
    if let Ok(n) = name.parse::<usize>() {
        if n >= 1 {
            if let Some(p) = proj.get(n - 1) {
                return proj_sort_collation(p, src_cols, out_cols, conn_coll);
            }
            if let Some(c) = column_sort_collation(out_cols, n - 1) {
                return Ok(Some(c));
            }
        }
        return Ok(None);
    }
    if let Some(idx) = find_column(out_cols, name) {
        if let Some(p) = proj.get(idx) {
            if let Some(c) = proj_sort_collation(p, src_cols, out_cols, conn_coll)? {
                return Ok(Some(c));
            }
        }
        if let Some(c) = column_sort_collation(out_cols, idx) {
            return Ok(Some(c));
        }
    }
    if let Some(idx) = find_column(src_cols, name) {
        return Ok(column_sort_collation(src_cols, idx));
    }
    Ok(None)
}

pub(crate) fn exec_select_single(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    virtuals: &VirtualMap,
) -> SqlResult<Outcome> {
    // Reject duplicate table/alias names in the same multi-table scope.
    if !sel.joins.is_empty() && !in_derived() {
        let has_unqualified_col = sel.items.iter().any(|it| match it {
            SelectItem::Col(n) => !n.contains('.'),
            SelectItem::Expr(Expr::Col(n), _) => !n.contains('.'),
            _ => false,
        });
        let mut aliases: HashSet<String> = HashSet::new();
        let mut full_names: HashSet<String> = HashSet::new();
        let mut unaliased_logical: HashSet<String> = HashSet::new();
        let mut check_source = |table: Option<&str>, alias: &Option<String>, out: &mut Option<MysqlError>| {
            let logical = table
                .map(|t| split_table(t).1.to_ascii_lowercase())
                .unwrap_or_default();
            let full = table
                .map(|t| qualify_table_name(session, t).to_ascii_lowercase())
                .unwrap_or_default();
            if let Some(a) = alias {
                let al = a.to_ascii_lowercase();
                if aliases.contains(&al) {
                    if sel.joins.iter().any(|j| j.on.is_some()) {
                        *out = Some(MysqlError::new(
                            1052,
                            "23000",
                            "Column in field list is ambiguous".to_string(),
                        ));
                    } else {
                        *out = Some(MysqlError::new(
                            1066,
                            "42000",
                            format!("Not unique table/alias: '{}'", al),
                        ));
                    }
                    return;
                }
                if unaliased_logical.contains(&al) {
                    *out = Some(MysqlError::new(1066, "42000", format!("Not unique table/alias: '{}'", al)));
                    return;
                }
                aliases.insert(al);
            } else if let Some(t) = table {
                let lg = split_table(t).1.to_ascii_lowercase();
                let fq = qualify_table_name(session, t).to_ascii_lowercase();
                if full_names.contains(&fq) || aliases.contains(&lg) {
                    if has_unqualified_col && !aliases.contains(&lg) {
                        *out = Some(MysqlError::new(1052, "23000", "Column in field list is ambiguous"));
                    } else {
                        *out = Some(MysqlError::new(1066, "42000", format!("Not unique table/alias: '{}'", lg)));
                    }
                    return;
                }
                full_names.insert(fq);
                unaliased_logical.insert(lg);
            } else {
                return;
            }
            let _ = logical;
            let _ = full;
        };
        let mut err: Option<MysqlError> = None;
        if sel.table.is_some() || sel.table_alias.is_some() {
            check_source(sel.table.as_deref(), &sel.table_alias, &mut err);
        }
        for j in &sel.joins {
            check_source(Some(&j.table), &j.alias, &mut err);
        }
        if let Some(e) = err {
            return Err(e);
        }
    }
    // Aggregates are not allowed in WHERE (checked before any scan runs so the
    // raw aggregate call is never evaluated as a scalar expression).
    if let Some(f) = &sel.filter {
        let mut inner = Vec::new();
        collect_aggs(f, &mut inner);
        if !inner.is_empty() {
            return Err(MysqlError::new(
                1111,
                "HY000",
                "Invalid use of group function",
            ));
        }
        if expr_contains_window(f) {
            return Err(MysqlError::new(
                3593,
                "HY000",
                "You cannot use the window function in this context.",
            ));
        }
    }
    if let Some(h) = &sel.having {
        if expr_contains_window(h) {
            return Err(MysqlError::new(
                3593,
                "HY000",
                "You cannot use the window function in this context.",
            ));
        }
    }
    for g in &sel.group_by {
        if expr_contains_window(g) {
            return Err(MysqlError::new(
                3593,
                "HY000",
                "You cannot use the window function in this context.",
            ));
        }
    }
    // `information_schema` is a virtual, read-only schema.
    let virtual_source: Option<(Vec<Column>, Vec<StoredRow>)> = match &sel.table {
        Some(name) => {
            let (schema, table) = split_table(name);
            if table.eq_ignore_ascii_case("dual") && sel.joins.is_empty() {
                Some((Vec::new(), vec![StoredRow::new(0, Vec::new())]))
            } else if is_information_schema(schema) && sel.joins.is_empty() {
                let (mut columns, rows) = information_schema_rows(access, table, session).ok_or_else(|| {
                    MysqlError::new(1146, "42S02", format!("Unknown table '{}'", name))
                })?;
                let qualifier = sel.table_alias.clone().unwrap_or_else(|| table.to_string());
                for c in &mut columns {
                    c.qualifier = (qualifier.clone()).into();
                    c.qualifier_full = (name.to_string()).into();
                }
                let stored = rows
                    .into_iter()
                    .enumerate()
                    .map(|(i, values)| StoredRow::new(i as u64, values))
                    .collect();
                Some((columns, stored))
            } else if sel.joins.is_empty() {
                if let Some(vt) = lookup_virtual(virtuals, name) {
                    let qualifier = sel.table_alias.clone().unwrap_or_else(|| table.to_string());
                    let mut cols = vt.columns.clone();
                    for c in &mut cols {
                        c.qualifier = (qualifier.clone()).into();
                        c.qualifier_full = (name.to_string()).into();
                    }
                    Some((cols, vt.rows.clone()))
                } else if access.has_views() {
                    if let Some(vt) = materialize_view(access, session, name, virtuals)? {
                        let qualifier = sel.table_alias.clone().unwrap_or_else(|| table.to_string());
                        let mut cols = vt.columns;
                        for c in &mut cols {
                            c.qualifier = qualifier.clone().into();
                            c.qualifier_full = name.to_string().into();
                        }
                        Some((cols, vt.rows))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        }
        None => None,
    };

    let mut prefiltered = false;
    let mut preordered = false;
    let mut source_schema: Option<TableSchema> = None;
    let mut locked_table: Option<String> = None;
    let (src_cols, src_rows): (Vec<Column>, Vec<StoredRow>) = match virtual_source {
        Some(source) => source,
        None => {
            if let Some(rows_exprs) = &sel.values {
                let ncols = rows_exprs.first().map(|r| r.len()).unwrap_or(0);
                let mut cols = Vec::with_capacity(ncols);
                for i in 0..ncols {
                    let ty = rows_exprs
                        .first()
                        .and_then(|r| r.get(i))
                        .map(|e| infer_type(e, &[]))
                        .unwrap_or(DataType::VarChar(255));
                    cols.push(Column::new(&format!("column_{}", i), ty));
                }
                let mut stored = Vec::with_capacity(rows_exprs.len());
                for (ri, r) in rows_exprs.iter().enumerate() {
                    if r.len() != ncols {
                        return Err(MysqlError::new(
                            1136,
                            "21S01",
                            "Column count doesn't match value count",
                        ));
                    }
                    let mut vals = Vec::with_capacity(ncols);
                    for e in r {
                        vals.push(eval_expr(access, e, &[], &[], session)?);
                    }
                    stored.push(StoredRow::new(ri as u64, vals));
                }
                (cols, stored)
            } else if let Some(sub) = sel.derived.as_deref() {
                if sel.joins.is_empty() {
                    let _derived_guard = DerivedGuard::enter();
                    let resolved = resolve_select(access, session, sub, virtuals)?;
                    let out = exec_select_query(access, session, &resolved, virtuals)?;
                    let Outcome::Rows { columns, rows } = out else {
                        return Err(MysqlError::new(1105, "HY000", "derived table did not return rows"));
                    };
                    let alias = sel.table_alias.clone().unwrap_or_else(|| "derived".to_string());
                    let mut cols = columns;
                    if !sel.table_alias_cols.is_empty() {
                        if sel.table_alias_cols.len() != cols.len() {
                            return Err(MysqlError::new(
                                1136,
                                "21S01",
                                "Column count doesn't match value count",
                            ));
                        }
                        for (c, n) in cols.iter_mut().zip(sel.table_alias_cols.iter()) {
                            c.name = (n.clone()).into();
                        }
                    }
                    for c in &mut cols {
                        c.qualifier = (alias.clone()).into();
                    }
                    let stored = rows
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| StoredRow::new(i as u64, v))
                        .collect();
                    (cols, stored)
                } else {
                    let (cols, rows) = load_joined_sources(access, session, sel, virtuals)?;
                    let stored = rows
                        .into_iter()
                        .enumerate()
                        .map(|(i, values)| StoredRow::new(i as u64, values))
                        .collect();
                    (cols, stored)
                }
            } else {
                match &sel.table {
        Some(name) if sel.joins.is_empty() => {
            let full_qual = name.clone();
            access.touch(name)?;
            let schema = require_schema(&*access, name, session)?;
            if !sel.group_by.is_empty() {
                source_schema = Some(schema.clone());
            }
            let qualifier = sel.table_alias.clone().unwrap_or(full_qual);
            let table_lock = if let Some(lock) = sel.lock {
                Some(match lock {
                    SelectLock::Update => DbLockMode::IntentionExclusive,
                    SelectLock::Share => DbLockMode::IntentionShared,
                })
            } else if session.isolation == IsolationLevel::Serializable {
                Some(DbLockMode::Shared)
            } else {
                None
            };
            if let Some(mode) = table_lock {
                lock_table_for(&*access, session, name, mode)?;
            }
            locked_table = Some(name.clone());
            let rows_est = access.table_row_count(name);
            let mut plan = if yasql_storage_api::dirty_view_conn().is_some() {
                Plan::Scan
            } else {
                plan_for(&schema, &sel.filter, rows_est)
            };
            if matches!(plan, Plan::Scan) && !sel.order.is_empty() {
                if let Some((label, index_cols, desc)) = order_index_for(&schema, &sel.order) {
                    plan = Plan::IndexOrder {
                        label,
                        index_cols,
                        desc,
                    };
                }
            }
            if let Some((_, index_cols)) = plan_index_cols(&plan) {
                if matches!(plan, Plan::Ref { .. } | Plan::Range { .. })
                    && order_matches_index(&schema, &sel.order, index_cols).is_some()
                {
                    preordered = true;
                }
                if matches!(plan, Plan::IndexOrder { .. }) {
                    preordered = true;
                }
            }
            let meta = plan_meta(&plan, &schema, sel, &sel.filter, rows_est);
            let schema_ncols = schema.columns.len();
            let mut cols: Vec<Column> = schema.columns;
            if !sel.table_alias_cols.is_empty() {
                if sel.table_alias_cols.len() != cols.len() {
                    return Err(MysqlError::new(1136, "21S01", "Column count doesn't match value count"));
                }
                for (c, n) in cols.iter_mut().zip(sel.table_alias_cols.iter()) {
                    c.name = (n.clone()).into();
                }
            }
            let single_full = if sel.table_alias.is_some() {
                qualifier.clone()
            } else {
                qualify_table_name(session, name)
            };
            for c in &mut cols {
                c.qualifier = (qualifier.clone()).into();
                c.qualifier_full = (single_full.clone()).into();
            }
            let rows = match plan {
                Plan::IndexOrder {
                    index_cols, desc, ..
                } => {
                    let entries = access.index_entries(
                        name,
                        &index_cols,
                        &[],
                        None,
                        None,
                        desc,
                    )?;
                    match entries {
                        Some(entries) => {
                            let mut out = Vec::with_capacity(entries.len());
                            for (id, partial) in entries {
                                if let Some(p) = &meta.pushed {
                                    if !eval_bool(access, p, &cols, &partial, session)? {
                                        continue;
                                    }
                                }
                                if meta.using_index {
                                    out.push(StoredRow::new(id, partial));
                                } else if let Some(row) = access.get_row(name, id)? {
                                    out.push(row);
                                }
                            }
                            out
                        }
                        None => {
                            preordered = false;
                            access.scan(name)?
                        }
                    }
                }
                Plan::Const {
                    index_cols,
                    values,
                    ..
                } => match access.lookup_unique(name, &index_cols, &values)? {
                    Some(id) => {
                        let mut partial = vec![Value::Null; schema_ncols];
                        for (ci, col) in index_cols.iter().enumerate() {
                            if let Some(v) = values.get(ci) {
                                partial[*col] = v.clone();
                            }
                        }
                        let keep = match &meta.pushed {
                            Some(p) => eval_bool(access, p, &cols, &partial, session)?,
                            None => true,
                        };
                        if !keep {
                            Vec::new()
                        } else if meta.using_index {
                            vec![StoredRow::new(id, partial)]
                        } else {
                            access.get_row(name, id)?.into_iter().collect()
                        }
                    }
                    None => Vec::new(),
                },
                Plan::Ref {
                    index_cols,
                    values,
                    ..
                } => {
                    let desc = meta.order_desc.unwrap_or(false);
                    let topk = if meta.pushed.is_none()
                        && meta.post.is_none()
                        && sel.lock.is_none()
                        && !sel.distinct
                        && sel.group_by.is_empty()
                        && sel.having.is_none()
                        && sel.offset == 0
                        && sel.order.len() == 1
                        && sel.limit.is_some()
                        && select_aggregate_specs(sel).is_empty()
                    {
                        let (oname, asc) = &sel.order[0];
                        if !oname.starts_with("__expr:") {
                            find_column(&cols, oname).and_then(|oi| {
                                let pk_count = cols.iter().filter(|c| c.primary_key).count();
                                if pk_count == 1 && cols[oi].primary_key {
                                    Some((oi, !*asc, sel.limit.unwrap() as usize))
                                } else {
                                    None
                                }
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((order_col, order_desc, limit)) = topk {
                        if let Some(rows) = access.index_eq_topk_by_col(
                            name,
                            &index_cols,
                            &values,
                            order_col,
                            order_desc,
                            limit,
                        )? {
                            preordered = true;
                            rows
                        } else {
                            let entries = access.index_entries(
                                name,
                                &index_cols,
                                &values,
                                None,
                                None,
                                desc,
                            )?;
                            match entries {
                                Some(mut entries) => {
                                    if !meta.ordered {
                                        entries.sort_by_key(|(id, _)| *id);
                                    }
                                    let mut out = Vec::with_capacity(entries.len());
                                    for (id, partial) in entries {
                                        if let Some(p) = &meta.pushed {
                                            if !eval_bool(access, p, &cols, &partial, session)? {
                                                continue;
                                            }
                                        }
                                        if meta.using_index {
                                            out.push(StoredRow::new(id, partial));
                                        } else if let Some(row) = access.get_row(name, id)? {
                                            out.push(row);
                                        }
                                    }
                                    out
                                }
                                None => {
                                    preordered = false;
                                    match access.lookup_index_eq(name, &index_cols, &values)? {
                                        Some(ids) => {
                                            let mut out = Vec::with_capacity(ids.len());
                                            for id in ids {
                                                if let Some(row) = access.get_row(name, id)? {
                                                    out.push(row);
                                                }
                                            }
                                            out
                                        }
                                        None => access.scan(name)?,
                                    }
                                }
                            }
                        }
                    } else {
                    let entries = access.index_entries(
                        name,
                        &index_cols,
                        &values,
                        None,
                        None,
                        desc,
                    )?;
                    match entries {
                        Some(mut entries) => {
                            if !meta.ordered {
                                entries.sort_by_key(|(id, _)| *id);
                            }
                            let mut out = Vec::with_capacity(entries.len());
                            for (id, partial) in entries {
                                if let Some(p) = &meta.pushed {
                                    if !eval_bool(access, p, &cols, &partial, session)? {
                                        continue;
                                    }
                                }
                                if meta.using_index {
                                    out.push(StoredRow::new(id, partial));
                                } else if let Some(row) = access.get_row(name, id)? {
                                    out.push(row);
                                }
                            }
                            out
                        }
                        None => {
                            preordered = false;
                            match access.lookup_index_eq(name, &index_cols, &values)? {
                                Some(ids) => {
                                    let mut out = Vec::with_capacity(ids.len());
                                    for id in ids {
                                        if let Some(row) = access.get_row(name, id)? {
                                            out.push(row);
                                        }
                                    }
                                    out
                                }
                                None => access.scan(name)?,
                            }
                        }
                    }
                    }
                }
                Plan::Range {
                    index_cols,
                    eq_values,
                    lo,
                    hi,
                    use_secondary,
                    ..
                } => {
                    let lo_ref = lo.as_ref().map(|(v, inc)| (v, *inc));
                    let hi_ref = hi.as_ref().map(|(v, inc)| (v, *inc));
                    let desc = meta.order_desc.unwrap_or(false);
                    let entries = if use_secondary {
                        access.index_entries(
                            name,
                            &index_cols,
                            &eq_values,
                            lo_ref,
                            hi_ref,
                            desc,
                        )?
                    } else {
                        access.index_entries(
                            name,
                            &index_cols,
                            &[],
                            lo_ref,
                            hi_ref,
                            desc,
                        )?
                    };
                    match entries {
                        Some(mut entries) => {
                            if !meta.ordered {
                                entries.sort_by_key(|(id, _)| *id);
                            }
                            let mut out = Vec::with_capacity(entries.len());
                            for (id, partial) in entries {
                                if let Some(p) = &meta.pushed {
                                    if !eval_bool(access, p, &cols, &partial, session)? {
                                        continue;
                                    }
                                }
                                if meta.using_index {
                                    out.push(StoredRow::new(id, partial));
                                } else if let Some(row) = access.get_row(name, id)? {
                                    out.push(row);
                                }
                            }
                            out
                        }
                        None => {
                            preordered = false;
                            let ids = if use_secondary {
                                access.lookup_index_range(
                                    name,
                                    &index_cols,
                                    &eq_values,
                                    lo_ref,
                                    hi_ref,
                                )?
                            } else {
                                access.lookup_range(name, index_cols[0], lo_ref, hi_ref)?
                            };
                            match ids {
                                Some(ids) => {
                                    let mut out = Vec::with_capacity(ids.len());
                                    for id in ids {
                                        if let Some(row) = access.get_row(name, id)? {
                                            out.push(row);
                                        }
                                    }
                                    out
                                }
                                None => access.scan(name)?,
                            }
                        }
                    }
                }
                Plan::Scan => match &sel.filter {
                    Some(f) if fast_pred_supported(f, &cols) => {
                        prefiltered = true;
                        let cols_ref = &cols;
                        let compiled = compile_fast_pred(f, cols_ref);
                        let mut err: Option<MysqlError> = None;
                        let rows = access.scan_filtered(name, &mut |values: &[Value]| {
                            if err.is_some() {
                                return false;
                            }
                            match compiled.eval(values) {
                                Ok(k) => k,
                                Err(e) => {
                                    err = Some(e);
                                    false
                                }
                            }
                        })?;
                        if let Some(e) = err {
                            return Err(e);
                        }
                        rows
                    }
                    _ => access.scan(name)?,
                },
            };
            (cols, rows)
        }
        Some(_) => {
            let (cols, rows) = load_joined_sources(access, session, sel, virtuals)?;
            // JOIN ON expressions are validated eagerly so unknown columns
            // error even when one side is empty.
            for j in &sel.joins {
                if let Some(on) = &j.on {
                    validate_expr(on, &cols)?;
                }
            }
            let stored = rows
                .into_iter()
                .enumerate()
                .map(|(i, values)| StoredRow::new(i as u64, values))
                .collect();
            (cols, stored)
        }
        None => (Vec::new(), vec![StoredRow::new(0, Vec::new())]),
                }
            }
        }
    };

    let (mut out_cols, proj, dyn_cols) = plan_projection(&src_cols, sel.table.is_some() || sel.derived.is_some() || sel.values.is_some(), &sel.items)?;
    refine_output_types(access, session, sel, &mut out_cols);
    if let Some(f) = &sel.filter {
        validate_expr(f, &src_cols)?;
    }

    // ORDER BY targets may be output ordinals, output columns, source columns or expressions.
    for (name, _) in &sel.order {
        if name.starts_with("__expr:") {
            continue;
        }
        let is_ordinal = name
            .parse::<usize>()
            .map(|n| n >= 1 && n <= out_cols.len())
            .unwrap_or(false);
        let is_known = find_column(&out_cols, name).is_some() || find_column(&src_cols, name).is_some();
        if !is_ordinal && !is_known {
            return Err(MysqlError::new(
                1054,
                "42S22",
                format!("Unknown column '{}' in 'order clause'", name),
            ));
        }
    }

    // Aggregates are not allowed in WHERE.
    if let Some(f) = &sel.filter {
        let mut inner = Vec::new();
        collect_aggs(f, &mut inner);
        if !inner.is_empty() {
            return Err(MysqlError::new(
                1111,
                "HY000",
                "Invalid use of group function",
            ));
        }
    }

    // Filter (already applied by the storage scan when `prefiltered`).
    let mut matched: Vec<StoredRow> = if prefiltered {
        src_rows
    } else {
        let mut out: Vec<StoredRow> = Vec::with_capacity(src_rows.len());
        for row in src_rows {
            let keep = match &sel.filter {
                Some(f) => eval_bool(access, f, &src_cols, &row.values, session)?,
                None => true,
            };
            if keep {
                out.push(row);
            }
        }
        out
    };

    if let (Some(table), Some(lock)) = (locked_table.as_deref(), sel.lock) {
        let mode = match lock {
            SelectLock::Update => DbLockMode::Exclusive,
            SelectLock::Share => DbLockMode::Shared,
        };
        if let Some(schema) = access.schema(table) {
            lock_filter_gaps(
                access,
                session,
                table,
                &src_cols,
                &schema,
                &sel.filter,
                mode,
            )?;
        }
        for row in &matched {
            if access.is_transactional() {
                lock_row_for(&*access, session, table, row.id, mode)?;
            } else {
                access.probe_row(
                    session.conn_id,
                    table,
                    row.id,
                    mode,
                    lock_wait_ms(session),
                )?;
            }
        }
        access.refresh_read_view()?;
        let mut fresh_rows: Vec<StoredRow> = Vec::with_capacity(matched.len());
        for row in matched {
            let Some(fresh) = access.get_row(table, row.id)? else {
                continue;
            };
            let keep = match &sel.filter {
                Some(f) => eval_bool(access, f, &src_cols, &fresh.values, session)?,
                None => true,
            };
            if keep {
                fresh_rows.push(fresh);
            }
        }
        matched = fresh_rows;
    }
    let specs = select_aggregate_specs(sel);
    let grouped = !sel.group_by.is_empty() || !specs.is_empty();
    validate_only_full_group_by(
        session,
        sel,
        &src_cols,
        source_schema.as_ref(),
        &out_cols,
        grouped,
    )?;
    let windows = select_windows(sel);
    let win_maps: Option<Vec<HashMap<String, Value>>> = if !windows.is_empty() && !grouped {
        Some(compute_windows(access, &windows, &matched, &src_cols, session)?)
    } else {
        None
    };

    // Fast path for plain SELECT (no aggregates, no DISTINCT): avoid
    // projecting/ordering rows that LIMIT is going to discard anyway.
    if !grouped && !sel.distinct && sel.having.is_none() {
        if sel.order.is_empty() || preordered {
            let offset = sel.offset as usize;
            let end = match sel.limit {
                Some(l) => offset.saturating_add(l as usize).min(matched.len()),
                None => matched.len(),
            };
            let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(end.saturating_sub(offset));
            if offset < end {
                for ri in offset..end {
                    let row = &matched[ri];
                    let wm = win_maps.as_ref().map(|m| &m[ri]);
                    let mut out = Vec::with_capacity(proj.len());
                    for p in &proj {
                        let v = match p {
                            Proj::Source(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
                            Proj::Value(e) => {
                                eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                            }
                        };
                        out.push(v);
                    }
                    out_rows.push(out);
                }
            }
            refine_dynamic_types(&dyn_cols, &mut out_cols, &out_rows);
            return Ok(Outcome::Rows {
                columns: out_cols,
                rows: out_rows,
            });
        }

        enum OrdSrc {
            Out(usize),
            Src(usize),
            Expr(Expr),
        }
        let mut ord_srcs: Vec<OrdSrc> = Vec::with_capacity(sel.order.len());
        let mut ord_colls: Vec<Option<String>> = Vec::with_capacity(sel.order.len());
        let conn_coll = crate::engine::expr::connection_collation(session);
        for (name, _) in &sel.order {
            if name.starts_with("__expr:") {
                let expr = yasql_sql::parser::parse_order_expr_sql(name)?;
                let coll = order_name_collation(name, &proj, &out_cols, &src_cols, &conn_coll)?;
                ord_colls.push(coll);
                ord_srcs.push(OrdSrc::Expr(expr));
                continue;
            }
            let src = if let Ok(n) = name.parse::<usize>() {
                if n >= 1 && n <= proj.len() {
                    OrdSrc::Out(n - 1)
                } else if let Some(idx) = find_column(&src_cols, name) {
                    OrdSrc::Src(idx)
                } else {
                    return Err(MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in 'order clause'", name),
                    ));
                }
            } else if let Some(idx) = find_column(&out_cols, name) {
                OrdSrc::Out(idx)
            } else if let Some(idx) = find_column(&src_cols, name) {
                OrdSrc::Src(idx)
            } else {
                return Err(MysqlError::new(
                    1054,
                    "42S22",
                    format!("Unknown column '{}' in 'order clause'", name),
                ));
            };
            let coll = order_name_collation(name, &proj, &out_cols, &src_cols, &conn_coll)?;
            ord_colls.push(coll);
            ord_srcs.push(src);
        }
        let n = matched.len();
        let mut keys: Vec<Vec<Value>> = Vec::with_capacity(n);
        for (ri, row) in matched.iter().enumerate() {
            let wm = win_maps.as_ref().map(|m| &m[ri]);
            let mut row_keys = Vec::with_capacity(ord_srcs.len());
            for src in &ord_srcs {
                let v = match src {
                    OrdSrc::Src(idx) => row.values.get(*idx).cloned().unwrap_or(Value::Null),
                    OrdSrc::Out(oi) => match &proj[*oi] {
                        Proj::Source(si) => row.values.get(*si).cloned().unwrap_or(Value::Null),
                        Proj::Value(e) => {
                            eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                        }
                    },
                    OrdSrc::Expr(e) => {
                        eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                    }
                };
                row_keys.push(v);
            }
            keys.push(row_keys);
        }
        let mut idx: Vec<usize> = (0..n).collect();
        let cmp = |a: &usize, b: &usize| -> Ordering {
            for (k, (_, asc)) in sel.order.iter().enumerate() {
                let ord = cmp_for_sort_coll(&keys[*a][k], &keys[*b][k], ord_colls.get(k).and_then(|c| c.as_deref()));
                if ord != Ordering::Equal {
                    return if *asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        };
        let offset = sel.offset as usize;
        let want = match sel.limit {
            Some(l) => offset.saturating_add(l as usize),
            None => n,
        };
        if want < n {
            if want > 0 {
                idx.select_nth_unstable_by(want, cmp);
                idx[..want].sort_by(cmp);
                idx.truncate(want);
            } else {
                idx.clear();
            }
        } else if n > 1 {
            idx.sort_by(cmp);
        }
        let end = match sel.limit {
            Some(l) => offset.saturating_add(l as usize).min(idx.len()),
            None => idx.len(),
        };
        let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(end.saturating_sub(offset));
        if offset < end {
            for &ri in &idx[offset..end] {
                let row = &matched[ri];
                let wm = win_maps.as_ref().map(|m| &m[ri]);
                let mut out = Vec::with_capacity(proj.len());
                for p in &proj {
                    let v = match p {
                        Proj::Source(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
                        Proj::Value(e) => {
                            eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                        }
                    };
                    out.push(v);
                }
                out_rows.push(out);
            }
        }
        refine_dynamic_types(&dyn_cols, &mut out_cols, &out_rows);
        return Ok(Outcome::Rows {
            columns: out_cols,
            rows: out_rows,
        });
    }

    // Project.
    let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(matched.len());
    // Row that ORDER BY evaluates against for each output row (the source row,
    // or the group's first row for grouped queries).
    let mut origin_rows: Vec<Vec<Value>> = Vec::with_capacity(matched.len());
    let mut row_aggs: Vec<Option<HashMap<String, Value>>> = Vec::with_capacity(matched.len());

    if grouped {
        let group_exprs = resolve_group_by(&sel.group_by, &sel.items)?;
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut index: HashMap<Vec<String>, usize> = HashMap::new();
        for (i, row) in matched.iter().enumerate() {
            let mut key = Vec::with_capacity(group_exprs.len());
            for e in &group_exprs {
                let v = eval_expr(access, e, &src_cols, &row.values, session)?;
                let conn_coll = crate::engine::expr::connection_collation(session);
                key.push(crate::engine::expr::collation_dedup_key(&v, e, &src_cols, &conn_coll)?);
            }
            match index.get(&key) {
                Some(gi) => groups[*gi].push(i),
                None => {
                    index.insert(key, groups.len());
                    groups.push(vec![i]);
                }
            }
        }
        // an aggregate without GROUP BY always yields exactly one row
        if groups.is_empty() && group_exprs.is_empty() {
            groups.push(Vec::new());
        }

        struct GroupCtx {
            first: Vec<Value>,
            aggs: HashMap<String, Value>,
        }
        let mut ctxs: Vec<GroupCtx> = Vec::new();
        for idxs in groups {
            let first = match idxs.first() {
                Some(i) => matched[*i].values.clone(),
                None => vec![Value::Null; src_cols.len()],
            };
            let mut aggs: HashMap<String, Value> = HashMap::new();
            for spec in &specs {
                let v = compute_aggregate(access, spec, &idxs, &matched, &src_cols, session)?;
                aggs.insert(expr_text(spec), v);
            }
            if let Some(h) = &sel.having {
                let h = substitute_select_aliases(h, &sel.items, &src_cols);
                let rewritten = substitute_aggs(&h, &aggs);
                if !eval_bool(access, &rewritten, &src_cols, &first, session)? {
                    continue;
                }
            }
            ctxs.push(GroupCtx { first, aggs });
        }
        let group_wins: Option<Vec<HashMap<String, Value>>> = if !windows.is_empty() {
            let cols_ref = &src_cols;
            let ctxs_ref = &ctxs;
            let conn_coll = crate::engine::expr::connection_collation(session);
            Some(compute_windows_with(&windows, ctxs.len(), &src_cols, &conn_coll, |e, gi| {
                let ctx = &ctxs_ref[gi];
                let rewritten = substitute_aggs(e, &ctx.aggs);
                eval_expr(access, &rewritten, cols_ref, &ctx.first, session)
            })?)
        } else {
            None
        };
        for (gi, ctx) in ctxs.iter().enumerate() {
            let wm = group_wins.as_ref().map(|m| &m[gi]);
            let mut out = Vec::with_capacity(proj.len());
            for p in &proj {
                let v = match p {
                    Proj::Source(i) => ctx.first.get(*i).cloned().unwrap_or(Value::Null),
                    Proj::Value(e) => {
                        let rewritten = if let Some(map) = wm {
                            substitute_aggs(&substitute_windows(e, map), &ctx.aggs)
                        } else {
                            substitute_aggs(e, &ctx.aggs)
                        };
                        eval_expr(access, &rewritten, &src_cols, &ctx.first, session)?
                    }
                };
                out.push(v);
            }
            out_rows.push(out);
            origin_rows.push(ctx.first.clone());
            row_aggs.push(Some(ctx.aggs.clone()));
        }
    } else {
        for (ri, row) in matched.iter().enumerate() {
            let wm = win_maps.as_ref().map(|m| &m[ri]);
            let mut out = Vec::with_capacity(proj.len());
            for p in &proj {
                let v = match p {
                    Proj::Source(i) => row.values.get(*i).cloned().unwrap_or(Value::Null),
                    Proj::Value(e) => {
                        eval_with_windows(access, e, &src_cols, &row.values, session, wm)?
                    }
                };
                out.push(v);
            }
            out_rows.push(out);
            origin_rows.push(row.values.clone());
            row_aggs.push(None);
        }
    }

    // HAVING on a non-grouped query filters projected rows (it may refer
    // to select aliases, e.g. `SELECT age AS total ... HAVING total > 300`).
    if !grouped {
        if let Some(h) = &sel.having {
            let mut kept_rows = Vec::with_capacity(out_rows.len());
            let mut kept_origin = Vec::with_capacity(origin_rows.len());
            let mut kept_aggs = Vec::with_capacity(row_aggs.len());
            let old_aggs = std::mem::take(&mut row_aggs);
            for (i, row) in out_rows.into_iter().enumerate() {
                let keep = match eval_bool(access, h, &out_cols, &row, session) {
                    Ok(v) => v,
                    Err(_) => eval_bool(access, h, &src_cols, &origin_rows[i], session)?,
                };
                if keep {
                    kept_rows.push(row);
                    kept_origin.push(origin_rows[i].clone());
                    kept_aggs.push(old_aggs.get(i).cloned().flatten());
                }
            }
            out_rows = kept_rows;
            origin_rows = kept_origin;
            row_aggs = kept_aggs;
        }
    }

    // DISTINCT.
    if sel.distinct {
        let mut seen = std::collections::HashSet::new();
        let mut unique = Vec::with_capacity(out_rows.len());
        let mut unique_origin = Vec::with_capacity(origin_rows.len());
        let mut unique_aggs = Vec::with_capacity(row_aggs.len());
        let old_aggs = std::mem::take(&mut row_aggs);
        for (ri, row) in out_rows.drain(..).enumerate() {
            let mut key = Vec::with_capacity(row.len());
            for (i, v) in row.iter().enumerate() {
                let coll = match proj.get(i) {
                    Some(Proj::Source(ci)) => src_cols
                        .get(*ci)
                        .map(|c| c.collation.to_string())
                        .filter(|c| !c.is_empty()),
                    Some(Proj::Value(e)) => {
                        {
                            let conn_coll = crate::engine::expr::connection_collation(session);
                            crate::engine::expr::collation_for_expr(e, &src_cols, &conn_coll)?
                        }
                    }
                    None => None,
                };
                if let (Some(c), Value::Str(s)) = (coll, v) {
                    let norm = yasql_core::charset::normalize_collation(s, &c)
                        .map_err(crate::engine::expr::map_charset_err)?;
                    key.push(format!("c\u{1f}{}\u{1f}{}", c, norm));
                } else {
                    key.push(dedup_key(v));
                }
            }
            if seen.insert(key) {
                unique.push(row);
                unique_origin.push(origin_rows[ri].clone());
                unique_aggs.push(old_aggs.get(ri).cloned().flatten());
            }
        }
        out_rows = unique;
        origin_rows = unique_origin;
        row_aggs = unique_aggs;
    }

    // Sort.
    if !sel.order.is_empty() {
        let mut keys: Vec<Vec<Value>> = Vec::with_capacity(out_rows.len());
        for (i, out_row) in out_rows.iter().enumerate() {
            let mut row_keys = Vec::with_capacity(sel.order.len());
            for (name, _) in &sel.order {
                row_keys.push(order_key_value(
                    access,
                    session,
                    name,
                    &out_cols,
                    out_row,
                    &src_cols,
                    &origin_rows[i],
                    row_aggs.get(i).and_then(|x| x.as_ref()),
                )?);
            }
            keys.push(row_keys);
        }
        let conn_coll = crate::engine::expr::connection_collation(session);
        let order_colls: Vec<Option<String>> = sel
            .order
            .iter()
            .map(|(name, _)| order_name_collation(name, &proj, &out_cols, &src_cols, &conn_coll))
            .collect::<SqlResult<Vec<_>>>()?;
        let mut idx: Vec<usize> = (0..out_rows.len()).collect();
        idx.sort_by(|a, b| {
            for (k, (_, asc)) in sel.order.iter().enumerate() {
                let ord = cmp_for_sort_coll(&keys[*a][k], &keys[*b][k], order_colls.get(k).and_then(|c| c.as_deref()));
                if ord != Ordering::Equal {
                    return if *asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        });
        let sorted: Vec<Vec<Value>> = idx
            .into_iter()
            .map(|i| std::mem::take(&mut out_rows[i]))
            .collect();
        out_rows = sorted;
    }

    let total_rows_before_limit = out_rows.len() as u64;
    // OFFSET / LIMIT.
    let offset = sel.offset as usize;
    if offset > 0 {
        if offset >= out_rows.len() {
            out_rows.clear();
        } else {
            out_rows.drain(0..offset);
        }
    }
    if let Some(limit) = sel.limit {
        out_rows.truncate(limit as usize);
    }

    session.last_found_rows = if sel.calc_found_rows {
        total_rows_before_limit
    } else {
        out_rows.len() as u64
    };
    refine_dynamic_types(&dyn_cols, &mut out_cols, &out_rows);
    Ok(Outcome::Rows {
        columns: out_cols,
        rows: out_rows,
    })
}

