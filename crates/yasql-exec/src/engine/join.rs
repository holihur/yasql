use super::*;

pub(crate) fn expr_resolves_in_cols(e: &Expr, cols: &[Column]) -> bool {
    fn walk(e: &Expr, cols: &[Column], out: &mut bool) {
        if !*out {
            return;
        }
        match e {
            Expr::Col(name) => {
                if resolve_column(cols, name).is_err() {
                    *out = false;
                }
            }
            Expr::Lit(_) | Expr::Param(_) | Expr::UserVar(_) | Expr::Default => {}
            Expr::Row(_) => {
                *out = false;
            }
            Expr::Star | Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Window { .. } => {
                *out = false;
            }
            Expr::Func(_, args) => {
                for a in args {
                    walk(a, cols, out);
                }
            }
            Expr::Bin(l, _, r) => {
                walk(l, cols, out);
                walk(r, cols, out);
            }
            Expr::Not(x) | Expr::Neg(x) | Expr::Cast(x, _) | Expr::IsNull(x, _) => walk(x, cols, out),
            Expr::Like(a, b, _) => {
                walk(a, cols, out);
                walk(b, cols, out);
            }
            Expr::In(a, list, _) => {
                walk(a, cols, out);
                for x in list {
                    walk(x, cols, out);
                }
            }
            Expr::Between(a, b, c, _) => {
                walk(a, cols, out);
                walk(b, cols, out);
                walk(c, cols, out);
            }
            Expr::Case { operand, whens, default } => {
                if let Some(o) = operand {
                    walk(o, cols, out);
                }
                for (c, v) in whens {
                    walk(c, cols, out);
                    walk(v, cols, out);
                }
                if let Some(d) = default {
                    walk(d, cols, out);
                }
            }
        }
    }
    let mut ok = true;
    walk(e, cols, &mut ok);
    ok
}

pub(crate) fn conjuncts_matching_cols(filter: &Option<Expr>, cols: &[Column]) -> Option<Expr> {
    let f = filter.as_ref()?;
    let mut conjs = Vec::new();
    split_conjuncts(f, &mut conjs);
    let keep: Vec<Expr> = conjs
        .into_iter()
        .filter(|c| expr_resolves_in_cols(c, cols))
        .collect();
    and_exprs(keep)
}

pub(crate) fn join_index_candidate(schema: &TableSchema, col: usize) -> Option<(String, Vec<usize>, bool)> {
    let mut candidates: Vec<(String, Vec<usize>, bool)> = schema
        .lookup_indexes()
        .into_iter()
        .filter(|(_, cols, _)| cols.first().copied() == Some(col))
        .collect();
    candidates.sort_by_key(|(_, cols, _)| cols.len());
    let (label, cols, _unique) = candidates.into_iter().next()?;
    let unique_full = cols.len() == 1
        && schema
            .unique_groups()
            .iter()
            .any(|(_, uc)| uc.as_slice() == cols.as_slice());
    Some((label, cols, unique_full))
}

pub(crate) fn collect_join_eq_pairs(on: &Expr, left_cols: &[Column], right_cols: &[Column]) -> Vec<(usize, usize)> {
    let mut combined = left_cols.to_vec();
    combined.extend_from_slice(right_cols);
    let mut conjs = Vec::new();
    split_conjuncts(on, &mut conjs);
    let mut pairs = Vec::new();
    for c in conjs {
        if let Expr::Bin(l, BinOp::Eq, r) = c {
            let a = match &*l {
                Expr::Col(n) => resolve_column(&combined, n).ok(),
                _ => None,
            };
            let b = match &*r {
                Expr::Col(n) => resolve_column(&combined, n).ok(),
                _ => None,
            };
            if let (Some(a), Some(b)) = (a, b) {
                let ll = left_cols.len();
                if a < ll && b >= ll {
                    pairs.push((a, b - ll));
                } else if b < ll && a >= ll {
                    pairs.push((b, a - ll));
                }
            }
        }
    }
    pairs
}

pub(crate) fn fetch_plan_rows_no_cover(
    access: &mut dyn TableAccess,
    session: &mut Session,
    name: &str,
    schema: &TableSchema,
    cols: &[Column],
    plan: &Plan,
    filter: &Option<Expr>,
) -> SqlResult<Vec<StoredRow>> {
    let mut rows: Vec<StoredRow> = match plan {
        Plan::Const { index_cols, values, .. } => match access.lookup_unique(name, index_cols, values)? {
            Some(id) => access.get_row(name, id)?.into_iter().collect(),
            None => Vec::new(),
        },
        Plan::Ref { index_cols, values, .. } => match access.lookup_index_eq(name, index_cols, values)? {
            Some(ids) => {
                let mut out = Vec::new();
                for id in ids {
                    if let Some(r) = access.get_row(name, id)? {
                        out.push(r);
                    }
                }
                out
            }
            None => access.scan(name)?,
        },
        Plan::Range { index_cols, eq_values, lo, hi, use_secondary, .. } => {
            let lo_ref = lo.as_ref().map(|(v, inc)| (v, *inc));
            let hi_ref = hi.as_ref().map(|(v, inc)| (v, *inc));
            let ids = if *use_secondary {
                access.lookup_index_range(name, index_cols, eq_values, lo_ref, hi_ref)?
            } else {
                access.lookup_range(name, index_cols[0], lo_ref, hi_ref)?
            };
            match ids {
                Some(ids) => {
                    let mut out = Vec::new();
                    for id in ids {
                        if let Some(r) = access.get_row(name, id)? {
                            out.push(r);
                        }
                    }
                    out
                }
                None => access.scan(name)?,
            }
        }
        Plan::IndexOrder { index_cols, desc, .. } => {
            match access.index_entries(name, index_cols, &[], None, None, *desc)? {
                Some(entries) => {
                    let mut out = Vec::new();
                    for (id, _) in entries {
                        if let Some(r) = access.get_row(name, id)? {
                            out.push(r);
                        }
                    }
                    out
                }
                None => access.scan(name)?,
            }
        }
        Plan::Scan => access.scan(name)?,
    };
    if let Some(f) = filter {
        let mut kept = Vec::with_capacity(rows.len());
        for r in rows.drain(..) {
            if eval_bool(access, f, cols, &r.values, session)? {
                kept.push(r);
            }
        }
        rows = kept;
    }
    let _ = schema;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup_join_rows(
    access: &mut dyn TableAccess,
    _session: &mut Session,
    name: &str,
    schema: &TableSchema,
    right_col: usize,
    index_cols: &[usize],
    unique_full: bool,
    value: &Value,
) -> SqlResult<Option<Vec<StoredRow>>> {
    if value.is_null() {
        return Ok(Some(Vec::new()));
    }
    let coerce_col = Column::new("join_key", schema.columns[right_col].ty);
    let Some(key) = coerce_value(value.clone(), &coerce_col).ok() else {
        return Ok(None);
    };
    let mut out = Vec::new();
    if unique_full {
        if let Some(id) = access.lookup_unique(name, index_cols, std::slice::from_ref(&key))? {
            if let Some(r) = access.get_row(name, id)? {
                out.push(r);
            }
        }
    } else {
        match access.lookup_index_eq(name, index_cols, std::slice::from_ref(&key))? {
            Some(ids) => {
                for id in ids {
                    if let Some(r) = access.get_row(name, id)? {
                        out.push(r);
                    }
                }
            }
            None => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// Load the base table plus every JOIN, producing the combined column list and
/// the joined rows (INNER drops non-matching left rows, LEFT keeps them with
/// NULLs).
pub(crate) fn load_joined_sources(
    access: &mut dyn TableAccess,
    session: &mut Session,
    sel: &SelectStmt,
    virtuals: &VirtualMap,
) -> SqlResult<(Vec<Column>, Vec<Vec<Value>>)> {
    let all_inner = sel.joins.iter().all(|j| j.kind == JoinKind::Inner);
    let base = sel.table.clone().unwrap_or_default();
    let mut vt_opt = lookup_virtual(virtuals, &base).cloned();
    if vt_opt.is_none() && sel.derived.is_none() {
        vt_opt = materialize_view(access, session, &base, virtuals)?;
    }
    let base_qualifier = sel
        .table_alias
        .clone()
        .unwrap_or_else(|| {
            let (db, t) = split_table(&base);
            if db.map(|d| !d.is_empty() && d.eq_ignore_ascii_case(&session.db)).unwrap_or(false) {
                t.to_string()
            } else {
                base.clone()
            }
        });
    let base_full_qual = sel
        .table_alias
        .clone()
        .unwrap_or_else(|| qualify_table_name(session, &base));
    let info_base: Option<(Vec<Column>, Vec<StoredRow>)> = {
        let (db, t) = split_table(&base);
        if is_information_schema(db) {
            if let Some((cols, rows)) = information_schema_rows(access, t, session) {
                let stored = rows
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| StoredRow::new(i as u64, v))
                    .collect();
                Some((cols, stored))
            } else {
                return Err(MysqlError::new(
                    1146,
                    "42S02",
                    format!("Unknown table '{}'", base),
                ));
            }
        } else {
            None
        }
    };
    let (mut cols, base_rows): (Vec<Column>, Vec<StoredRow>) = if let Some(sub) = sel.derived.as_deref() {
        let _derived_guard = DerivedGuard::enter();
        let resolved = resolve_select(access, session, sub, virtuals)?;
        let out = exec_select_query(access, session, &resolved, virtuals)?;
        let Outcome::Rows { columns, rows } = out else {
            return Err(MysqlError::new(1105, "HY000", "derived table did not return rows"));
        };
        let mut cols = columns;
        if !sel.table_alias_cols.is_empty() && sel.table_alias_cols.len() == cols.len() {
            for (c, n) in cols.iter_mut().zip(sel.table_alias_cols.iter()) {
                c.name = (n.clone()).into();
            }
        }
        for c in &mut cols {
            c.qualifier = (base_qualifier.clone()).into();
        }
        let stored: Vec<StoredRow> = rows
            .into_iter()
            .enumerate()
            .map(|(i, v)| StoredRow::new(i as u64, v))
            .collect();
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &cols)
        } else {
            None
        };
        if let Some(wf) = &base_where {
            let mut kept = Vec::with_capacity(stored.len());
            for r in stored {
                if eval_bool(access, wf, &cols, &r.values, session)? {
                    kept.push(r);
                }
            }
            (cols, kept)
        } else {
            (cols, stored)
        }
    } else if let Some((mut cols, base_rows)) = info_base {
        for c in &mut cols {
            c.qualifier = (base_qualifier.clone()).into();
        }
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &cols)
        } else {
            None
        };
        let mut kept = Vec::new();
        if let Some(wf) = &base_where {
            for r in base_rows {
                if eval_bool(access, wf, &cols, &r.values, session)? {
                    kept.push(r);
                }
            }
        } else {
            kept = base_rows;
        }
        (cols, kept)
    } else if let Some(vt) = vt_opt {
        let mut cols = vt.columns;
        for c in &mut cols {
            c.qualifier = (base_qualifier.clone()).into();
        }
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &cols)
        } else {
            None
        };
        let mut base_rows = vt.rows;
        if let Some(wf) = &base_where {
            let mut kept = Vec::with_capacity(base_rows.len());
            for r in base_rows.drain(..) {
                if eval_bool(access, wf, &cols, &r.values, session)? {
                    kept.push(r);
                }
            }
            base_rows = kept;
        }
        (cols, base_rows)
    } else {
        access.touch(&base)?;
        let base_schema = require_schema(&*access, &base, session)?;
        let cols: Vec<Column> = base_schema
            .columns
            .iter()
            .map(|c| {
                let mut c = c.clone();
                c.qualifier = (base_qualifier.clone()).into();
                c
            })
            .collect();
        let base_where = if all_inner {
            conjuncts_matching_cols(&sel.filter, &cols)
        } else {
            None
        };
        let rows_est = access.table_row_count(&base);
        let plan = plan_for(&base_schema, &base_where, rows_est);
        let base_rows = fetch_plan_rows_no_cover(
            access,
            session,
            &base,
            &base_schema,
            &cols,
            &plan,
            &base_where,
        )?;
        (cols, base_rows)
    };
    for c in &mut cols {
        c.qualifier_full = (base_full_qual.clone()).into();
    }
    let mut rows: Vec<Vec<Value>> = base_rows.into_iter().map(|r| r.values).collect();

    for join in &sel.joins {
        let join_table = join.table.clone();
        let qualifier = join
            .alias
            .clone()
            .unwrap_or_else(|| {
                let (db, t) = split_table(&join.table);
                if db.map(|d| !d.is_empty() && d.eq_ignore_ascii_case(&session.db)).unwrap_or(false) {
                    t.to_string()
                } else {
                    join.table.clone()
                }
            });
        let join_full_qual = join
            .alias
            .clone()
            .unwrap_or_else(|| qualify_table_name(session, &join.table));
        let mut rvt_opt = lookup_virtual(virtuals, &join.table).cloned();
        if rvt_opt.is_none() {
            rvt_opt = materialize_view(access, session, &join.table, virtuals)?;
        }
        let mut right_schema_opt: Option<TableSchema> = None;
        let (jdb, _) = split_table(&join_table);
        let join_is_info = is_information_schema(jdb);
        let (right_cols, mut right_rows): (Vec<Column>, Vec<StoredRow>) = if let Some(sub) = join.derived.as_deref() {
            let _derived_guard = DerivedGuard::enter();
            let resolved = resolve_select(access, session, sub, virtuals)?;
            let out = exec_select_query(access, session, &resolved, virtuals)?;
            let Outcome::Rows { columns, rows } = out else {
                return Err(MysqlError::new(1105, "HY000", "derived join did not return rows"));
            };
            let mut cols = columns;
            for c in &mut cols {
                c.qualifier = (qualifier.clone()).into();
            }
            let stored = rows
                .into_iter()
                .enumerate()
                .map(|(i, v)| StoredRow::new(i as u64, v))
                .collect();
            (cols, stored)
        } else if let Some(vt) = rvt_opt {
            let mut cols = vt.columns;
            for c in &mut cols {
                c.qualifier = (qualifier.clone()).into();
            }
            (cols, vt.rows)
        } else if join_is_info {
            let (_, t) = split_table(&join_table);
            let Some((mut cols, rows)) = information_schema_rows(access, t, session) else {
                return Err(MysqlError::new(1146, "42S02", format!("Unknown table '{}'", join_table)));
            };
            if !sel.table_alias_cols.is_empty() && sel.table_alias_cols.len() == cols.len() {
                for (c, n) in cols.iter_mut().zip(sel.table_alias_cols.iter()) {
                    c.name = (n.clone()).into();
                }
            }
            for c in &mut cols {
                c.qualifier = (qualifier.clone()).into();
            }
            let stored = rows
                .into_iter()
                .enumerate()
                .map(|(i, v)| StoredRow::new(i as u64, v))
                .collect();
            (cols, stored)
        } else {
            access.touch(&join_table)?;
            let schema = require_schema(&*access, &join_table, session)?;
            right_schema_opt = Some(schema.clone());
            let cols: Vec<Column> = schema
                .columns
                .iter()
                .map(|c| {
                    let mut c = c.clone();
                    c.qualifier = (qualifier.clone()).into();
                    c
                })
                .collect();
            let right_where = if all_inner {
                conjuncts_matching_cols(&sel.filter, &cols)
            } else {
                None
            };
            let rows_est = access.table_row_count(&join_table);
            let plan = plan_for(&schema, &right_where, rows_est);
            let right_rows = fetch_plan_rows_no_cover(
                access,
                session,
                &join_table,
                &schema,
                &cols,
                &plan,
                &right_where,
            )?;
            (cols, right_rows)
        };
        let mut right_cols = right_cols;
        for c in &mut right_cols {
            c.qualifier_full = (join_full_qual.clone()).into();
        }
        // Right-side WHERE predicates (if any) are pushed to both fixed scan
        // and index join-lookup candidates.
        let right_where = if all_inner && right_schema_opt.is_some() {
            conjuncts_matching_cols(&sel.filter, &right_cols)
        } else {
            None
        };

        // Determine USING / NATURAL common-column pairs (indices into the
        // pre-join left and right column lists).
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        let merge_join = join.natural || join.using.is_some();
        if join.natural {
            for (li, lc) in cols.iter().enumerate() {
                if lc.merged_away {
                    continue;
                }
                if pairs
                    .iter()
                    .any(|(pli, _)| cols[*pli].name.eq_ignore_ascii_case(&lc.name))
                {
                    continue;
                }
                let left_hits = cols
                    .iter()
                    .filter(|c| !c.merged_away && c.name.eq_ignore_ascii_case(&lc.name))
                    .count();
                if left_hits > 1 {
                    return Err(MysqlError::new(
                        1052,
                        "23000",
                        format!("Column '{}' in from clause is ambiguous", lc.name),
                    ));
                }
                let right_hits: Vec<usize> = right_cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.merged_away && c.name.eq_ignore_ascii_case(&lc.name))
                    .map(|(i, _)| i)
                    .collect();
                if right_hits.len() > 1 {
                    return Err(MysqlError::new(
                        1052,
                        "23000",
                        format!("Column '{}' in from clause is ambiguous", lc.name),
                    ));
                }
                if let Some(&ri) = right_hits.first() {
                    pairs.push((li, ri));
                }
            }
        } else if let Some(names) = &join.using {
            for name in names {
                let left_hits: Vec<usize> = cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.merged_away && c.name.eq_ignore_ascii_case(name))
                    .map(|(i, _)| i)
                    .collect();
                let right_hits: Vec<usize> = right_cols
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.merged_away && c.name.eq_ignore_ascii_case(name))
                    .map(|(i, _)| i)
                    .collect();
                if left_hits.is_empty() || right_hits.is_empty() {
                    return Err(MysqlError::new(
                        1054,
                        "42S22",
                        format!("Unknown column '{}' in 'from clause'", name),
                    ));
                }
                if left_hits.len() > 1 || right_hits.len() > 1 {
                    return Err(MysqlError::new(
                        1052,
                        "23000",
                        format!("Column '{}' in from clause is ambiguous", name),
                    ));
                }
                pairs.push((left_hits[0], right_hits[0]));
            }
        }

        enum LayoutItem {
            Synth(usize, usize),
            Left(usize),
            Right(usize),
        }
        let mut layout: Vec<LayoutItem> = Vec::new();
        let mut visible: Vec<Column> = Vec::new();
        if merge_join {
            // Common columns first (merged, unqualified), then remaining left
            // columns, then remaining right columns.
            for &(li, ri) in &pairs {
                let mut c = cols[li].clone();
                c.qualifier = "".into();
                c.merged_away = false;
                c.primary_key = false;
                c.unique = false;
                c.auto_increment = false;
                c.default = None;
                c.nullable = true;
                let _ = ri;
                visible.push(c);
                layout.push(LayoutItem::Synth(li, ri));
            }
            for (i, c) in cols.iter().enumerate() {
                if c.merged_away || pairs.iter().any(|(li, _)| *li == i) {
                    continue;
                }
                visible.push(c.clone());
                layout.push(LayoutItem::Left(i));
            }
            for (i, c) in right_cols.iter().enumerate() {
                if c.merged_away || pairs.iter().any(|(_, ri)| *ri == i) {
                    continue;
                }
                visible.push(c.clone());
                layout.push(LayoutItem::Right(i));
            }
            // Keep existing hidden qualified originals (from earlier USING
            // joins) and add the current pair's originals as hidden columns.
            for (i, c) in cols.iter().enumerate() {
                if c.merged_away {
                    visible.push(c.clone());
                    layout.push(LayoutItem::Left(i));
                }
            }
            for (i, c) in right_cols.iter().enumerate() {
                if c.merged_away {
                    visible.push(c.clone());
                    layout.push(LayoutItem::Right(i));
                }
            }
            for &(li, ri) in &pairs {
                let mut hl = cols[li].clone();
                hl.merged_away = true;
                visible.push(hl);
                layout.push(LayoutItem::Left(li));
                let mut hr = right_cols[ri].clone();
                hr.merged_away = true;
                visible.push(hr);
                layout.push(LayoutItem::Right(ri));
            }
        } else {
            for (i, c) in cols.iter().enumerate() {
                visible.push(c.clone());
                layout.push(LayoutItem::Left(i));
            }
            for (i, c) in right_cols.iter().enumerate() {
                visible.push(c.clone());
                layout.push(LayoutItem::Right(i));
            }
        }

        let on_cols: Vec<Column> = cols
            .iter()
            .cloned()
            .chain(right_cols.iter().cloned())
            .collect();
        // Push any WHERE conjuncts that become evaluable once this join's
        // columns are present. This keeps large multi-table inner joins from
        // materializing an unbounded intermediate cross product.
        let step_filter = if all_inner {
            conjuncts_matching_cols(&sel.filter, &on_cols)
        } else {
            None
        };
        let null_left = vec![Value::Null; cols.len()];
        let null_right = vec![Value::Null; right_cols.len()];
        let combine = |left: &[Value], right: &[Value]| -> Vec<Value> {
            let mut out = Vec::with_capacity(visible.len());
            for item in &layout {
                match item {
                    LayoutItem::Synth(li, ri) => {
                        let lv = left.get(*li).unwrap_or(&Value::Null);
                        if !lv.is_null() {
                            out.push(lv.clone());
                        } else {
                            out.push(right.get(*ri).cloned().unwrap_or(Value::Null));
                        }
                    }
                    LayoutItem::Left(i) => {
                        out.push(left.get(*i).cloned().unwrap_or(Value::Null));
                    }
                    LayoutItem::Right(i) => {
                        out.push(right.get(*i).cloned().unwrap_or(Value::Null));
                    }
                }
            }
            out
        };

        // Join path selection: use an index on the right table's equality
        // join key for INNER/LEFT joins when the right table does not have its
        // own better selective filter plan.
        let eq_pairs: Vec<(usize, usize)> = if merge_join {
            pairs.clone()
        } else if let Some(on) = &join.on {
            collect_join_eq_pairs(on, &cols, &right_cols)
        } else {
            Vec::new()
        };
        let mut join_lookup: Option<(usize, usize, Vec<usize>, bool)> = None;
        if join.kind != JoinKind::Right {
            if let Some(rschema) = &right_schema_opt {
                let right_plan_is_scan = {
                    let right_where2 = if all_inner {
                        conjuncts_matching_cols(&sel.filter, &right_cols)
                    } else {
                        None
                    };
                    matches!(
                        plan_for(rschema, &right_where2, access.table_row_count(&join_table)),
                        Plan::Scan
                    )
                };
                if right_plan_is_scan {
                    for (li, rj) in &eq_pairs {
                        if let Some((_label, icols, uf)) = join_index_candidate(rschema, *rj) {
                            join_lookup = Some((*li, *rj, icols, uf));
                            break;
                        }
                    }
                }
            }
        }

        if join_lookup.is_none() {
            if let Some(wf) = &right_where {
                let mut kept = Vec::with_capacity(right_rows.len());
                for r in right_rows.drain(..) {
                    if eval_bool(access, wf, &right_cols, &r.values, session)? {
                        kept.push(r);
                    }
                }
                right_rows = kept;
            }
        }
        let mut next: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        let mut right_matched = vec![false; right_rows.len()];
        for left in &rows {
            let mut matched = false;
            let lookup_candidates: Option<Vec<StoredRow>> = if let Some((li, rj, icols, uf)) = &join_lookup {
                if let (Some(rschema), Some(lv)) = (&right_schema_opt, left.get(*li)) {
                    if lv.is_null() {
                        Some(Vec::new())
                    } else {
                        lookup_join_rows(access, session, &join_table, rschema, *rj, icols, *uf, lv)?
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(cands) = lookup_candidates {
                for right in cands {
                    if let Some(wf) = &right_where {
                        if !eval_bool(access, wf, &right_cols, &right.values, session)? {
                            continue;
                        }
                    }
                    let keep = if merge_join {
                        pairs.iter().all(|(li, rj)| {
                            let lv = left.get(*li).unwrap_or(&Value::Null);
                            let rv = right.values.get(*rj).unwrap_or(&Value::Null);
                            !lv.is_null()
                                && !rv.is_null()
                                && cmp_values(lv, rv) == Some(Ordering::Equal)
                        })
                    } else if let Some(e) = &join.on {
                        let mut combined = Vec::with_capacity(on_cols.len());
                        combined.extend_from_slice(left);
                        combined.extend_from_slice(&right.values);
                        eval_bool(access, e, &on_cols, &combined, session)?
                    } else {
                        true
                    };
                    if keep {
                        let combined = {
                            let mut c = Vec::with_capacity(on_cols.len());
                            c.extend_from_slice(left);
                            c.extend_from_slice(&right.values);
                            c
                        };
                        if let Some(sf) = &step_filter {
                            if !eval_bool(access, sf, &on_cols, &combined, session)? {
                                continue;
                            }
                        }
                        if next.len() >= 50_000 {
                            return Err(MysqlError::new(
                                1105,
                                "HY000",
                                "join intermediate result exceeds memory safety limit",
                            ));
                        }
                        next.push(combine(left, &right.values));
                        matched = true;
                    }
                }
            } else {
                for (ri, right) in right_rows.iter().enumerate() {
                    let keep = if merge_join {
                        pairs.iter().all(|(li, rj)| {
                            let lv = left.get(*li).unwrap_or(&Value::Null);
                            let rv = right.values.get(*rj).unwrap_or(&Value::Null);
                            !lv.is_null()
                                && !rv.is_null()
                                && cmp_values(lv, rv) == Some(Ordering::Equal)
                        })
                    } else if let Some(e) = &join.on {
                        let mut combined = Vec::with_capacity(on_cols.len());
                        combined.extend_from_slice(left);
                        combined.extend_from_slice(&right.values);
                        eval_bool(access, e, &on_cols, &combined, session)?
                    } else {
                        true
                    };
                    if keep {
                        let combined = {
                            let mut c = Vec::with_capacity(on_cols.len());
                            c.extend_from_slice(left);
                            c.extend_from_slice(&right.values);
                            c
                        };
                        if let Some(sf) = &step_filter {
                            if !eval_bool(access, sf, &on_cols, &combined, session)? {
                                continue;
                            }
                        }
                        if next.len() >= 50_000 {
                            return Err(MysqlError::new(
                                1105,
                                "HY000",
                                "join intermediate result exceeds memory safety limit",
                            ));
                        }
                        next.push(combine(left, &right.values));
                        matched = true;
                        right_matched[ri] = true;
                    }
                }
            }
            if !matched && join.kind == JoinKind::Left {
                next.push(combine(left, &null_right));
            }
        }
        if join.kind == JoinKind::Right {
            for (ri, right) in right_rows.iter().enumerate() {
                if !right_matched[ri] {
                    next.push(combine(&null_left, &right.values));
                }
            }
        }
        cols = visible;
        rows = next;
    }

    Ok((cols, rows))
}
